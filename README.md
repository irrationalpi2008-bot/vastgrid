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
  invented out of `1-2`, cells starting with `=` stay text.

Measured numbers are in [Benchmarks](#benchmarks).

## Features

What works today on `main`:

**Files**
- Open CSV and TSV of any size (delimiter detected; UTF-8 zero-copy, UTF-16 and legacy code pages
  transcoded once), and XLSX workbooks (streamed, rows appear progressively; shared strings,
  shared formulas, date detection from number formats, 1900 and 1904 date systems).
- Open from the File menu, the command line, drag and drop, or *Open Recent*.
- Save as CSV or as an Excel workbook (`.xlsx`). Saves are streamed to a temporary file and
  atomically renamed, and run in the background with progress.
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
  current sheet and also covers formulas; the document layer additionally supports Values/Formulas
  look-in and Sheet/Workbook scope, which the find panel does not expose yet.
- Column statistics panel: type, count, blanks, distinct count, min, max, mean, standard deviation,
  quantiles, top values and a histogram.
- Go To a cell (`Ctrl+G`, or type a reference such as `B12` or `A1:C10` in the name box).

**Editing and formulas**
- Edit cells in place or in the formula bar; Excel data-entry rules (`50%`, `1/2/2020`, `$5`,
  `(5)`, `1 1/2`, ...). Edits are an overlay: the source file is never modified until you save.
- Undo/redo, clear contents.
- Cut/copy/paste through the system clipboard as tab-separated text plus an HTML table
  (interoperates with Excel and Google Sheets); formulas keep working when pasted inside vastgrid
  (references are adjusted). The document layer has paste modes (All, Values, Formulas, Formats);
  the app currently always pastes everything.
- Fill down (`Ctrl+D`) and fill right (`Ctrl+R`). Fill series (numbers, dates, text with numbers)
  is implemented in the document layer; there is no fill handle to drag in the grid yet.
- Insert and delete rows and columns anywhere in a sheet (`Ctrl+Shift+=` / `Ctrl+-`), with
  Excel's formula reference updates (`#REF!` for deleted references) and undo.
- Formulas with Excel semantics: operators and precedence, A1/range/whole-column references,
  array constants, error values and propagation, 15-significant-digit comparison and display, and
  431 registered worksheet functions (math, statistics and distributions, text, logical, lookup
  including `XLOOKUP`/`XMATCH`, date and time, information, financial, engineering, database)
  plus the evaluator's own forms (`IF`, `OFFSET`, `INDIRECT`, ...). Dependency tracking with
  incremental recalculation; a "Calculating…" indicator in the status bar while it runs.
- Excel 365 dynamic arrays: `SEQUENCE`, `FILTER`, `SORT`, `SORTBY`, `UNIQUE` and friends spill into
  the cells below and to the right, and report `#SPILL!` when the target is blocked. `LET`,
  `LAMBDA` and the lambda helpers (`MAP`, `REDUCE`, `SCAN`, `BYROW`, `BYCOL`, `MAKEARRAY`) work.
- Excel number formats (sections, conditions, colours, dates and times, fractions, scientific,
  elapsed time) and Excel's 1900 date system including its leap-year quirk.

**Known gaps** (see the [roadmap](docs/index.md#roadmap)): no charts or pivot tables; saving as
XLSX drops charts, pivots, macros, images, comments and conditional formats without a warning yet,
fails above 1,048,576 rows (save as CSV instead), and writes spilled dynamic-array results as plain
values rather than dynamic-array formulas ([#23](https://github.com/irrationalpi2008-bot/vastgrid/issues/23));
undoing a column insert/delete does not restore custom column widths; CJK/emoji glyphs are not in the bundled font, no native macOS menu
bar, partial screen-reader support.

**Limits worth knowing**
- The XLSX memory budget (`ReadOptions::memory_budget`, 2 GiB recommended) is opt-in and off by
  default: without it a very large workbook is read fully into memory. With it, a sheet that does
  not fit is truncated at a row boundary and a warning says so.
- Copy and cut of up to 100,000 cells are built on the UI thread (so formulas and formats can be
  pasted back); larger copies are built on a worker as plain text.
- An XLSX file's first rows appear only after its `sharedStrings.xml` has been parsed.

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

You need [Rust](https://rustup.rs) (the stable toolchain; `rust-toolchain.toml` selects it).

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

`Ctrl` is `Cmd` on macOS.

| Action | Shortcut |
|---|---|
| Open file | `Ctrl+O` |
| Save as CSV | `Ctrl+S` |
| Find / Replace | `Ctrl+F` / `Ctrl+H`, then `Enter` for the next hit |
| Fill down / right | `Ctrl+D` / `Ctrl+R` |
| Insert / delete cells, rows or columns | `Ctrl+Shift+=` / `Ctrl+-` |
| Go to cell | `Ctrl+G` |
| Undo / Redo | `Ctrl+Z` / `Ctrl+Y` or `Ctrl+Shift+Z` |
| Cut / Copy / Paste | `Ctrl+X` / `Ctrl+C` / `Ctrl+V` |
| Select all | `Ctrl+A` |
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

The benchmark harness lives in [`crates/vg-bench`](crates/vg-bench): `vg-bench gen` writes a seeded
synthetic CSV (numeric, wide, quoted or ragged), `vg-bench run` measures open-to-first-row, full
index throughput, scroll fetch latency, sort, filter, search, column stats and peak memory. The
nightly [`bench` workflow](.github/workflows/bench.yml) runs it on a generated 5 GB file and fails
on a regression of more than 10%.

```sh
cargo run --release -p vg-bench -- gen --rows 60000000 --cols 12 --profile numeric --seed 1 --out big.csv
cargo run --release -p vg-bench -- run big.csv --json bench.json
```

<!-- BENCHMARK-PLACEHOLDER: replace this table with the numbers from crates/vg-bench/RESULTS.md
     once it is on main. Do not fill in numbers that were not measured. -->

> **Placeholder - results pending.** Published, reproducible numbers will come from
> `crates/vg-bench/RESULTS.md` (not on `main` yet). Until then this table is intentionally empty.

| Workload (5 GB CSV, 60M rows x 12 cols) | vastgrid | Excel | LibreOffice Calc |
|---|---|---|---|
| Open to first screen | *pending* | *pending* | *pending* |
| Full index / import | *pending* | *pending* | *pending* |
| Peak memory while browsing | *pending* | *pending* | *pending* |
| Sort one column | *pending* | *pending* | *pending* |
| Find a value | *pending* | *pending* | *pending* |

Design targets (not measurements) are listed in
[ARCHITECTURE.md §6](ARCHITECTURE.md#6-performance-strategy).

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
