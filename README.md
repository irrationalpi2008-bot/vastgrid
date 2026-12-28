# vastgrid

**A fast desktop spreadsheet for huge files.** vastgrid opens multi-gigabyte CSV and TSV files
near-instantly, scrolls through 100 million rows smoothly, reads and writes XLSX, and evaluates
Excel-compatible formulas. It is one small native binary for Windows, macOS and Linux, written in
Rust: no Electron, no webview, no runtime to install.

[Download](https://github.com/irrationalpi2008-bot/vastgrid/releases/latest) ·
[Documentation](docs/index.md) ·
[Architecture](ARCHITECTURE.md) ·
[Changelog](CHANGELOG.md) ·
[Contributing](CONTRIBUTING.md)

> **Status: early (0.1).** Everything listed under *Features* works on `main` and is covered by
> tests on all three operating systems, but expect rough edges. Please
> [report bugs](https://github.com/irrationalpi2008-bot/vastgrid/issues/new/choose).

## Why it is fast on big files

Excel and LibreOffice Calc import a CSV: they parse every byte, convert every cell into their own
in-memory cell objects and only then show the sheet. A 5 GB file means minutes of waiting and many
gigabytes of RAM, and both stop at 1,048,576 rows anyway. vastgrid treats the file on disk as the
database instead:

- **Memory-mapped, never loaded.** The CSV is mapped read-only. Cells are read straight from the
  map, and only for the rows on screen.
- **First screen in milliseconds.** The header and the first megabyte are parsed synchronously;
  the rest of the file is indexed in the background while you already scroll. Row numbers are
  shown as estimates (`~`) until indexing finishes.
- **Parallel, quote-correct indexing.** The indexer splits the file into chunks, works out each
  chunk's quote state with a SIMD `memchr` pass, and indexes all chunks in parallel. The index is
  sparse (one offset per 128 rows), so 100M rows cost about 6-12 MB of RAM.
- **The UI thread never touches the disk.** A dedicated viewport thread fetches cells and prefetches
  around the visible window; the grid is painted from the last fetched window, so scrolling never
  stalls on I/O. The grid uses 64-bit row positions, not pixel offsets, so it does not break down
  past ~17 million rows the way float-based scroll views do.
- **Responsive jumps.** `Ctrl+Arrow` edge-of-data searches run off the UI thread, so jumping
  across a huge sheet never freezes the window.
- **Bounded memory for sort, filter, search and stats.** Sort is an external parallel merge sort
  into a memory-mapped permutation file; filters are compressed (roaring) bitmaps; search runs
  directly on the mapped bytes in parallel; column statistics are a single streaming pass. Every
  long job shows progress and can be cancelled.
- **Lossless by default.** Opening a CSV never converts your data: no lost leading zeros, no dates
  invented out of `1-2`, cells starting with `=` stay text. Saving a CSV as an Excel workbook writes
  its numbers as numbers that look the same (`1,234.50`, `12%`, `$5`), and keeps as text what Excel
  would change: `00123`, dates, numbers of more than 15 digits, and in a file separated by semicolons
  numbers with a comma (`1,234` may be a decimal there; a tab-separated file with decimal commas is not recognised, and
  its `1,234` becomes 1234). A header row becomes row 1 of the worksheet:
  references in formulas move with the cells, but not those written as text (`INDIRECT("B1:B4")`),
  and `ROW(B2)` gives the new row number once it is calculated again.

Measured numbers are in [Benchmarks](#benchmarks): on a 4-vCPU cloud VM a 5 GB CSV shows its first
screen in 8 ms and is fully indexed in 1.2 s (warm page cache).

## Features

What works today on `main`:

**Files**
- Open CSV and TSV of any size (delimiter detected; UTF-8 zero-copy, UTF-16 and legacy code pages
  transcoded once), and XLSX workbooks (streamed, rows appear progressively, also for workbooks
  with a huge shared-strings part; shared strings, shared formulas, date detection from number
  formats, 1900 and 1904 date systems, defined names, Excel tables).
- Open from the File menu, the command line, drag and drop, or *Open Recent*.
- Save as CSV or as an Excel workbook (`.xlsx`). Saves are streamed to a temporary file and
  atomically renamed, and run in the background with progress. A workbook opened from XLSX keeps
  its defined names, Excel tables, cell comments (threaded ones too), conditional formatting, data
  validation and hyperlinks when saved again, also after rows or columns were inserted or deleted.
- Asks before closing a window with unsaved edits.
- The CSV reader/indexer, the XLSX reader, the formula parser and the number-format and date code
  have cargo-fuzz targets that run nightly in CI.

**Grid**
- Virtualized grid that stays smooth at 100M+ rows; live row count while a CSV is still indexing.
- Cell, range, row and column selection (click, Shift-click, Ctrl/Cmd-click for multiple ranges).
- Resize columns by dragging, auto-fit a column, freeze the first column or up to any column.
- Status bar with Sum / Average / Count of the selection, computed in the background.
- Light, dark or follow-the-system theme; window size and recent files are remembered.

**Data tools**
- Sort ascending/descending by any column (header menu).
- Filter a column by up to two conditions combined with AND/OR: equals, not equals, `>`, `>=`,
  `<`, `<=`, contains, does not contain, begins with, wildcard (`*`, `?`), blank, not blank,
  top N, bottom N. Sort and filter combine; *Clear sort & filter* restores the file order.
- Find (`Ctrl+F`) and Replace (`Ctrl+H`) with Excel wildcards (`*`, `?`, `~` escapes), *Match case*
  and *Whole cell*, next/previous hit, Replace all. The search runs in the background over the
  sheet or the whole workbook (*Within*), looking in formulas or values (*Look in*); hits on
  other sheets switch the sheet tab.
- Column statistics panel: type, count, blanks, distinct count, min, max, mean, standard deviation,
  quantiles, top values and a histogram.
- Go To a cell (`Ctrl+G`, or type a reference such as `B12` or `A1:C10` in the name box).

**Editing and formulas**
- Edit cells in place or in the formula bar; Excel data-entry rules (`50%`, `1/2/2020`, `$5`,
  `(5)`, `1 1/2`, ...). Edits are an overlay: the source file is never modified until you save.
- Undo/redo, clear contents.
- Cut/copy/paste through the system clipboard as tab-separated text plus an HTML table
  (interoperates with Excel and Google Sheets); formulas keep working when pasted inside vastgrid
  (references are adjusted). Paste Special (`Ctrl+Alt+V`) pastes only values, formulas or
  formats.
- Fill down (`Ctrl+D`) and fill right (`Ctrl+R`). Drag the fill handle (bottom-right corner of the
  selection) to fill a series (numbers, dates, text with numbers), with a preview of the last value;
  hold `Ctrl` to copy instead. Double-click the handle to fill down to the end of the adjacent
  column's data (left column first, then right), searched off the UI thread.
- Insert and delete rows and columns anywhere in a sheet (`Ctrl+Shift+=` / `Ctrl+-`), with
  Excel's formula reference updates (`#REF!` for deleted references) and undo.
- Add, duplicate, rename, reorder, hide, unhide and delete sheets: the sheet tabs (`+`, double-click
  to rename, drag to reorder, right-click for a menu) or the Insert, Format and Edit menus. Excel's
  rules for names apply. Formulas, defined names, tables, charts, pivot sources, conditional formats,
  validations and hyperlinks follow a renamed sheet; references to a deleted one become `#REF!`, and
  3D references shrink to the sheets left. Each is one undo step, deleting a sheet with everything
  on it included (no cells are copied for that, however big it is).
- Formulas with Excel semantics: operators and precedence, A1/range/whole-column references,
  array constants, error values and propagation, 15-significant-digit comparison and display, and
  432 registered worksheet functions (math, statistics and distributions, text, logical, lookup
  including `XLOOKUP`/`XMATCH`, date and time, information, financial, engineering, database)
  plus the evaluator's own forms (`IF`, `OFFSET`, `INDIRECT`, ...). Dependency tracking with
  incremental recalculation; a "Calculating…" indicator in the status bar while it runs.
- Excel 365 dynamic arrays: `SEQUENCE`, `FILTER`, `SORT`, `SORTBY`, `UNIQUE` and friends spill into
  the cells below and to the right, and report `#SPILL!` when the target is blocked; saving to
  XLSX writes them back as dynamic-array formulas, so Excel spills them again. `LET`,
  `LAMBDA` and the lambda helpers (`MAP`, `REDUCE`, `SCAN`, `BYROW`, `BYCOL`, `MAKEARRAY`) work,
  and so do `GROUPBY` and `PIVOTBY` (with `PERCENTOF`).
- Workbook- and sheet-scoped defined names (references, constants, formulas, `LAMBDA`s) are read
  from XLSX, evaluated, adjusted by row/column inserts and deletes, and saved again.
- Excel tables and structured references (`Sales[Amount]`, `[@Qty]`, `Sales[[#Totals],[Qty]]`)
  are read from and written to XLSX table parts; references follow inserted and deleted rows and
  columns of the table. Typing a value in the empty cell directly below a table (or directly right
  of it) grows it by a row (or column), as Excel's AutoCorrect does; a calculated column fills the
  new row. Pasting or filling a range that spans the table and touches the row below it (or the
  column right of it) grows it too, in one undo step. Filter and sort state of the table's
  AutoFilter is kept.
- `HYPERLINK` shows its friendly name (or the link text); the cell is not clickable.
- Cell formatting, end to end: bold, italic, underline (single/double), strikethrough, font name
  and size, font and fill colour, borders (outline, all, inside, per side; thin to thick, dashed,
  dotted, double, hair; any colour), horizontal and vertical alignment, indent, wrap text, merged
  cells (merge, merge & centre, merge across, unmerge) and the number-format categories General,
  Number, Currency, Accounting, Date, Time, Percentage, Fraction, Scientific, Text and Custom
  (validated). Use the formatting toolbar, the **Format** menu, the Format Cells dialog (`Ctrl+1`)
  or the shortcuts below; a format painter copies a cell's format onto the next selection. All of
  it is undoable, read from and written to XLSX (fonts, fills, borders, alignment, `<mergeCells>`,
  column and row styles) and drawn by the grid. Formatting whole columns or rows is one entry
  however long the sheet is (a million-row column costs the same as a cell); a CSV keeps values
  only, and saving a formatted sheet as CSV asks first and says formatting is lost. Copy, cut, paste (not Paste Special Values/Formulas), the fill handle and `Ctrl+D`/`Ctrl+R` carry
  formats; Paste Special **Formats** pastes only them. Rows grow to fit wrapped text and larger
  fonts in the cells shown. A formatted cell below or right of the data extends the sheet's used
  range, as in Excel: it is saved (as an empty cell) and a CSV save writes the empty rows and columns
  up to it. Merged cells
  are not shown while a sort or filter is active. Limits: the bundled font has no bold face, so
  bold is drawn by overstriking; font names other than monospace families draw in the app font;
  row heights cannot be set by hand, and those of a file are kept but not shown; merged cells are not copied by paste. Theme
  and palette colours of files you open are shown and stay theme colours when saved. What the grid
  does not draw is kept: rotated and shrunk text, patterns and gradients (drawn as one colour),
  diagonal borders, superscript, cell protection. Named cell styles are not kept, their looks are.
- Excel number formats (sections, conditions, colours, dates and times, fractions, scientific,
  elapsed time) and Excel's 1900 date system including its leap-year quirk.

**Known gaps** (see the [roadmap](docs/index.md#roadmap)): the type, series,
titles, legend, place and size of a chart can be edited, but not its formatting; pivot tables have no
calculated fields, label or value filters, collapsed items or slicers (a file pivot that uses them is kept
unchanged);
external-workbook references (`[1]Sheet1!A1`) calculate from the values cached in the file and are
refreshed only on request (Data > Edit Links); `GETPIVOTDATA`, `WEBSERVICE`,
`IMAGE` and the `CUBE*` functions are not supported. Saving an opened XLSX as XLSX carries over
how sheets look and print (frozen panes, zoom, gridlines, tab colour, row heights, page setup,
margins, headers and footers without their pictures, manual page breaks), hidden and grouped rows and
columns and a sheet's AutoFilter (the app itself does not apply any of these: it shows hidden rows and
columns), cell comments (legacy notes with their VML drawing, and threaded comments with their persons
part), conditional formatting (with the `dxf` styles it uses), data validation, hyperlinks, defined
names and Excel tables. On a sheet where rows or columns were inserted or deleted, comments (and
the threads and their fallback notes) move with their cells, the areas of conditional formats and
validations follow like Excel's and their formulas are rewritten (and re-anchored when the area's
top-left cell was deleted), also when they read a sheet that was edited; what cannot follow is
dropped and listed in the save warning: comments of deleted cells, and rules and validations whose
areas, or cells they read, were deleted. Extended (x14) conditional formats and validations are kept
the same way; other worksheet extensions (sparklines, for example) and notes that hold form controls
are not. A table keeps its
name, range, columns, formulas, totals row, filter buttons, filter and sort state, style and column
formatting (filter settings of a deleted column are dropped, and the save warning says so). Charts
and pivot tables are kept and follow inserted or deleted rows and columns; so are pictures and
shapes, which the app does not show yet. Shapes whose text is linked to a cell, pictures that link
to a place in the workbook, SmartArt, controls, macros, embedded objects, slicers and the like are dropped, and a
warning lists each of them (per sheet where it applies) in the save confirmation before the file
is written. Files written by vastgrid have not yet been opened in a real Excel. A sheet with more
than 1,048,576 rows is saved as XLSX in several worksheets (`Name`, `Name (2)`, ... within Excel's
31-character limit, each part holding 1,048,576 rows, or 1,048,575 data rows plus the header repeated
on top when the CSV was opened with a header row); the save dialog names the split first, formulas
on such a sheet are reported because their references cannot stay right across worksheets (so are
formulas of other sheets that refer into it; its comments, conditional formats, validations,
hyperlinks, pictures, shapes, tables that do not fit the first worksheet and defined names that reach past it are not
saved, and the dialog lists them), and a reopened file shows the parts as separate sheets (they are not rejoined); no native macOS menu bar; screen readers announce the active cell but not whole selected ranges; CJK and emoji text is drawn with fonts found on the system (colour emoji only where a colour-bitmap emoji font is installed, i.e. Linux and macOS; weak
shaping of complex scripts).

**Limits worth knowing**
- The XLSX memory budget (`ReadOptions::memory_budget`) is on by default at 2 GiB for the whole
  workbook: a sheet that does not fit is truncated at a row boundary and a warning says so (the
  truncated rows are also listed as lost when saving). `ReadOptions` can raise it or turn it off.
- A cell holds at most 32,767 characters, counted in UTF-16 units as Excel does. Typing, pasting
  or replacing text beyond that is refused with an error and changes nothing. A CSV field that
  long is cut to the limit on load, as Excel does on import, and the cut is listed in the
  warnings. XLSX text is never cut silently on save.
- Sheets hidden or "very hidden" in an opened XLSX keep that state on save. Format > Unhide Sheet
  lists the hidden ones, not the very hidden ones, as in Excel. The app opens on the sheet the file
  was saved on.
- A duplicated sheet's pivots read what the sheet's own read, also when that is on the sheet itself
  (as in Excel, where they share a cache).
  A conditional format or validation that reads a deleted sheet is
  removed (and listed before saving) rather than written with `#REF!`. A sheet cannot be deleted
  while a formula names it in a way vastgrid cannot read (`Sheet1!Name`): the message says which
  cell. A CSV file holds one sheet, so saving a workbook as CSV first says which sheets are left out.
  A CSV cannot be saved over itself while the workbook has other sheets.
- Rich text (bold, colour, font runs inside a cell) is kept for cells you do not edit, in
  shared and inline strings; an edited cell becomes plain text. At most 50,000 distinct rich
  strings (16 MiB of formatting, 500,000 cells) are kept per workbook, and runs over 8 KiB each
  or 64 KiB per string are not; whatever does not fit is saved as plain text and the save warning
  counts it. Phonetic (furigana) runs are not kept.
- LET and LAMBDA parameter names are shown as typed and written with Excel's `_xlpm.` prefix on
  save (including inside MAP, REDUCE, SCAN, BYROW, BYCOL, MAKEARRAY, GROUPBY and PIVOTBY
  lambdas); a worksheet function passed by name (`GROUPBY(A2:A9,B2:B9,SUM)`) is written with
  Excel's `_xleta.` prefix.
- Copy and cut of up to 100,000 cells are built on the UI thread (so formulas and formats can be
  pasted back); larger copies are built on a worker as plain text.
- The first rows of a big XLSX appear without waiting for all of its shared strings: a sheet waits
  only for the blocks of 4,096 strings its rows use. `sharedStrings.xml` parts up to 4 MiB are
  parsed before the file opens; for a bigger corrupt one the error is reported after the file has
  opened (as a warning and as a load error of the sheets that need the strings) instead of
  failing the open.

## Install

### From a release

Download the file for your platform from the
[latest release](https://github.com/irrationalpi2008-bot/vastgrid/releases/latest) and check it
against `SHA256SUMS.txt` (`sha256sum -c SHA256SUMS.txt --ignore-missing`, or
`Get-FileHash` on Windows).

| Platform | File | Notes |
|---|---|---|
| Windows 10/11 x64 | `vastgrid-<version>-x86_64.msi` | Installer: Start menu entry, adds `vastgrid` to `PATH`. |
| | `vastgrid-<version>-x86_64-pc-windows-msvc.zip` | Portable: unzip and run `vastgrid.exe`. |
| macOS 11+ (Apple silicon and Intel) | `vastgrid-<version>-macos-universal.dmg` | Drag `vastgrid.app` to Applications. |
| | `vastgrid-<version>-macos-universal.zip` | The same `.app`, zipped. |
| Linux x86_64 (glibc 2.35+: Ubuntu 22.04, Debian 12, Fedora 36 or newer) | `vastgrid-<version>-x86_64.AppImage` | `chmod +x` and run. |
| | `vastgrid_<version>_amd64.deb` | `sudo apt install ./vastgrid_<version>_amd64.deb` |
| | `vastgrid-<version>-x86_64-unknown-linux-gnu.tar.gz` | Binary, `.desktop` file and icon. |

The binaries are **not code-signed yet**, so the first launch needs one extra step:

- **Windows:** SmartScreen says "Windows protected your PC": click *More info* → *Run anyway*.
- **macOS:** Gatekeeper refuses to open an unidentified developer's app: right-click (or
  Control-click) `vastgrid.app` → *Open* → *Open*, or run
  `xattr -dr com.apple.quarantine /Applications/vastgrid.app`.
- **Linux:** the AppImage needs FUSE 2 (`sudo apt install libfuse2`), or run it with
  `--appimage-extract-and-run`.

vastgrid draws with OpenGL 3.3 (or OpenGL ES 3 / Wayland EGL); any GPU driver from the last decade,
or Mesa's software renderer, works.

### From source

You need [Rust](https://rustup.rs) (rustup installs the version pinned in `rust-toolchain.toml`).

```sh
git clone https://github.com/irrationalpi2008-bot/vastgrid
cd vastgrid
cargo run --release -p vg-app -- path/to/file.csv
# or: cargo install --path crates/vg-app    (installs the `vastgrid` binary)
```

On Linux install the windowing headers first:

```sh
sudo apt install libxkbcommon-dev libwayland-dev libx11-dev libgl1-mesa-dev   # Debian/Ubuntu
sudo dnf install libxkbcommon-devel wayland-devel libX11-devel mesa-libGL-devel  # Fedora
```

### Command line

```
vastgrid [FILE] [--demo [ROWS] [COLS]]

  FILE            CSV, TSV or XLSX file to open
  --demo          open a procedural demo table (default 1,000,000 x 26)
  --help          show this help
  --version       show the version
```

`vastgrid --demo 100M 30` opens a generated 100-million-row table without touching the disk,
handy for trying the grid. Numbers accept `_`, `,` and `k`/`M` suffixes.

## Keyboard shortcuts

`Ctrl` is `Cmd` on macOS, except where the table says otherwise.

| Action | Shortcut |
|---|---|
| Open file | `Ctrl+O` |
| Save as CSV | `Ctrl+S` |
| Find / Replace | `Ctrl+F` / `Ctrl+H` (macOS: `Cmd+Shift+H` or `Ctrl+H`), then `Enter` for the next hit |
| Fill down / right | `Ctrl+D` / `Ctrl+R` |
| Insert / delete cells, rows or columns | `Ctrl+Shift+=` / `Ctrl+-` |
| Go to cell | `Ctrl+G` or `F5` (also `Ctrl` on macOS) |
| Undo / Redo | `Ctrl+Z` / `Ctrl+Y` or `Ctrl+Shift+Z` |
| Cut / Copy / Paste | `Ctrl+X` / `Ctrl+C` / `Ctrl+V` |
| Paste Special | `Ctrl+Alt+V` (macOS: `Ctrl+Cmd+V`) |
| Select all | `Ctrl+A` |
| Bold / Italic / Underline / Strikethrough | `Ctrl+B` / `Ctrl+I` / `Ctrl+U` / `Ctrl+5` (macOS: `Cmd+Shift+X`) |
| Format Cells dialog | `Ctrl+1` |
| Number formats (also `Ctrl` on macOS) | `Ctrl+Shift+~` General, `!` Number, `$` Currency, `%` Percentage, `^` Scientific, `#` Date, `@` Time |
| Move | Arrow keys, `Page Up` / `Page Down`, `Home` / `End` |
| Jump to the edge of the data | `Ctrl+Arrow`, `Ctrl+Home`, `Ctrl+End` |
| Extend the selection | `Shift` + any move |
| Next cell down / up | `Enter` / `Shift+Enter` |
| Next cell right / left | `Tab` / `Shift+Tab` |
| Edit the active cell | `F2`, double-click, or just start typing |
| Clear the cell and edit | `Backspace` |
| Clear contents of the selection | `Delete` |
| Commit / cancel an edit | `Enter` or `Tab` / `Esc` |

Sort, filter, statistics, auto-fit and freeze are in each column header's menu.

## Architecture

vastgrid is a Cargo workspace of small crates with one-way dependencies:

```
vg-core      shared types and traits (TableSource, GridModel, Value, jobs) - no dependencies
vg-datetime  Excel date serials          vg-numfmt   number formats and data entry
vg-csv       mmap CSV reader/indexer     vg-xlsx     streaming XLSX reader and writer
vg-formula   parser, evaluator, recalc   vg-fn       worksheet function library
vg-query     sort, filter, search, stats jobs
vg-doc       document: source + edits + formulas + view, save
vg-grid      headless virtualization and viewport thread
vg-app       the egui/eframe desktop app (binary `vastgrid`)
vg-bench     data generator and end-to-end benchmarks
```

The UI only ever sees a `GridModel`; it never touches files, formulas or edits. Every long
operation is a cancellable background job. [ARCHITECTURE.md](ARCHITECTURE.md) has the full design:
data model, performance strategy, the Excel-fidelity rules and the risks.

## Benchmarks

The benchmark harness lives in [`crates/vg-bench`](crates/vg-bench). `vg-bench suite` generates
seeded synthetic CSV and XLSX files (100 MB, 1 GB and 5 GB of CSV-equivalent data) and runs every
scenario through `vg_doc::Document`, the same layer the app uses, each in a fresh process so its
peak memory is its own. Full results, methodology and the formula recalculation numbers are in
[`crates/vg-bench/RESULTS.md`](crates/vg-bench/RESULTS.md); the nightly
[`bench` workflow](.github/workflows/bench.yml) tracks regressions.

Machine: Intel(R) Xeon(R) Processor @ 2.10GHz, 4 logical CPUs, 16.87 GB RAM, linux 6.18.44-fc-v4990 x86_64.

Cells: time of the measured operation · peak RSS of its process (decimal MB/GB; warm page cache).

| scenario | format | 100M | 1G | 5G |
|---|---|---|---|---|
| first-rows | csv | 2 ms · 58 MB | 4 ms · 59 MB | 8 ms · 59 MB |
| first-rows | xlsx | 809 ms · 133 MB[^2] | 50 ms · 13 MB | skipped[^1] |
| load | csv | 20 ms · 107 MB | 201 ms · 1.01 GB | 1.2 s · 5.01 GB |
| load | xlsx | 1.6 s · 235 MB[^3] | 15.0 s · 2.09 GB[^3] | skipped[^1] |
| sort | csv | 95 ms · 145 MB | 1.6 s · 1.14 GB | 8.8 s · 5.14 GB |
| sort | xlsx | 87 ms · 299 MB | 72 ms · 2.15 GB | skipped[^1] |
| filter | csv | 55 ms · 107 MB | 421 ms · 1.01 GB | 2.0 s · 5.02 GB |
| filter | xlsx | 36 ms · 235 MB | 27 ms · 2.09 GB | skipped[^1] |
| stats | csv | 81 ms · 135 MB | 471 ms · 1.03 GB | 2.6 s · 5.03 GB |
| stats | xlsx | 72 ms · 267 MB | 53 ms · 2.12 GB | skipped[^1] |
| save | csv | 658 ms · 110 MB | 6.7 s · 1.01 GB | 32.3 s · 5.02 GB |
| save | xlsx | 4.0 s · 346 MB[^3] | 33.1 s · 2.52 GB[^3] | skipped[^1] |

[^1]: 5G as XLSX = 1048575 rows x 596 cols = 625M cells (the row limit forces width); the reader keeps every cell in RAM (~16 B/cell => ~10.0 GB) which exceeds the memory budget of 9.8 GB

[^2]: Not re-measured after the shared-strings change (progressive parse, 1G only): it was 809 ms when sharedStrings.xml had to be parsed completely first.

[^3]: Re-measured on 2026-12-23 after the XLSX load/save speed-up (threaded inflate, in-buffer fast path for plain cells, parallel-block DEFLATE with a zlib-rs backend). Before, on the same machine and data: load 4.5 s / 52.6 s, save 8.2 s / 97.7 s (100M / 1G; peak RSS 234 MB / 2.09 GB and 342 MB / 2.52 GB). Run-to-run spread at 100M is about +-15%. All other rows are not re-measured and keep their earlier values.

How to read it:
- *first-rows* is the time until the first screen of cells is ready; *load* is until the whole file
  is indexed (CSV) or loaded (XLSX). A CSV can be scrolled while it is still loading.
- CSV peak memory includes the memory-mapped file's resident pages, so it grows to roughly the
  file size when a scenario touches every row; that is reclaimable page cache, not heap.
- The "1G" XLSX is 1,048,575 rows x 120 columns (the row limit forces width), so XLSX sort, filter
  and stats on one column cost about the same at 100M and 1G.
- These are vastgrid's own numbers. Side-by-side Excel and LibreOffice Calc timings have not been
  measured yet and are not claimed here.

Reproduce:

```sh
cargo build --release -p vg-bench
./target/release/vg-bench suite --sizes 100M,1G,5G --dir /path/to/benchdata --out results.json --md results.md
```

## Contributing

Contributions are welcome: bug reports with a sample file, Excel-behaviour test cases, and code.
Read [CONTRIBUTING.md](CONTRIBUTING.md) for the build, test and review workflow; the short version:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace            # vg-app: cargo test -p vg-app (needs a display; xvfb-run on headless Linux)
```

Excel's behaviour is the specification. If you are unsure how Excel behaves, add the case to
`testdata/` marked `unverified` rather than guessing.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in vastgrid by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.

vastgrid is an independent project and is not affiliated with Microsoft. "Excel" is a trademark of
Microsoft Corporation; it is used here only to describe compatibility.
