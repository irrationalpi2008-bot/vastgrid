# Changelog

All notable changes to vastgrid are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Release notes on GitHub are taken
from the section whose heading matches the tag (`## [X.Y.Z]` for tag `vX.Y.Z`).

## [Unreleased]

### Changed
- `vg_core::CellProvider` has a provided method `sheets_between`, `vg_formula::RefEdit` has the
  sheet edits, and `vg_xlsx::WriteOptions` has `active`, the sheet the file opens on.
- Release workflow: optional Azure Trusted Signing for the Windows `.exe` and `.msi` (alongside the
  existing `.pfx` method), a check that notarization finished `Accepted` and that the stapled `.dmg`
  validates, Authenticode verification of the signed `.exe` and `.msi`, and release notes that mention
  unsigned binaries only for platforms that were not signed. Signing steps never run for pull
  requests and are skipped when their secrets are absent. New guide: `docs/signing.md`.

### Added
- Sheets can be added, renamed, reordered, hidden, unhidden and deleted: from the sheet tabs (`+`,
  double-click to rename, drag to reorder, right-click for a menu), the Insert, Format and Edit
  menus, and the native macOS menu. Names follow Excel's rules (31 characters, none of `: \ / ? * [ ]`,
  unique whatever the case), one sheet always stays visible, and deleting a sheet with data asks
  first. Formulas (3D references included), defined names, tables, charts, pivot sources, conditional
  formats, validations and hyperlinks follow; references to a deleted sheet become `#REF!` (a rule
  that reads one is removed and listed before saving). Every change is one undo step; a deleted
  sheet comes back with its charts, pivots, comments and tables, and its cells are never copied.
- An XLSX is saved in tab order and opens on the sheet that was shown; the app opens a file on its
  active tab too. Saving a workbook with several sheets as CSV first names the sheets that are
  left out; saving over the open CSV while the workbook has other sheets is refused, as they would
  be lost. A formula over several sheets of which one is a CSV's with a header row is saved in an XLSX
  as its value, which the save reports.
- Saving an opened XLSX keeps how its sheets look and print, which was lost without a warning: frozen
  panes, zoom, gridlines and the other view settings, tab colours, row heights set by hand, the default
  row height and column width, page setup, margins, print options, headers and footers (without their
  pictures) and manual page breaks. They follow inserted and deleted rows and columns and duplicated
  sheets. The app does not show them yet.
- Hidden rows and columns, groups of rows and columns and a sheet's own AutoFilter (its criteria and
  sort settings too) are kept when an opened XLSX is saved; they were dropped, with a warning. The app
  still shows the hidden rows and columns. Rows and columns inserted among hidden ones are not hidden.
  When a column the filter uses is deleted, or a filter cannot be kept, its rows are shown and the save
  warning says so. A table filter by colour no longer loses the colours it refers to.
- Pictures and shapes (text boxes, connectors, groups) are kept when an opened XLSX is saved, with their
  web links and their place in front of or behind the charts; they were dropped, with a warning. They
  move and resize with their cells and go with a duplicated sheet. The app does not show them yet.
  What needs other parts of the workbook (text linked to a cell, links to a place in the workbook,
  SmartArt, controls), and images over 64 MB (256 MB together), are still dropped and reported. A chart
  grouped with a picture, or with a link on it, is now reported as lost: it was written with a broken
  reference.
- Duplicate Sheet, in the sheet tabs' and the Format menu: a copy named `Name (2)` next to the sheet,
  with its cells, formats, sort and filter, tables, charts, pivots, comments, conditional formats,
  validations and hyperlinks, as one undo step. The cells are shared until either sheet is edited, so
  a sheet of millions of rows is duplicated at once. References of the sheet to itself mean the copy;
  its tables get names of their own (`Sales_2`), and defined names that refer to the sheet get a copy
  that belongs to the new one, as in Excel.
- Chart editing. Drag a chart to move it, or a handle of the selected one to resize it (Esc
  cancels); double-click it, or use Insert > Edit Chart… or its context menu, to change its type and
  stacking, title, axis titles, legend, and the names, categories and values of its series, or to add
  and remove series. Every change is one undo step. An edited chart of an XLSX is patched in its own
  XML: only what was changed is rewritten, and what vastgrid does not know (formatting, data labels,
  extensions) stays; an unedited chart is still written back byte for byte. Changing the type
  drops what the new type cannot have (label positions, error bars, trend lines of stacked charts).
- Charts are drawn with the file's series and point colours (theme colours included; the theme part is
  now kept on save when a sheet has charts), axis titles, the legend on its side, and all plot
  groups of combination charts (bars and lines, a secondary axis).
- Charts stay visible while the sheet is sorted or filtered. Rows a filter hides are not plotted
  unless the chart says so (`plotVisOnly` is 0), and a chart shrinks by the rows hidden under it when it
  sizes with its cells, as in Excel; under a sort, a chart plots its cells in the order shown.
- More of an XLSX is kept on save. The extended (x14) conditional formats and data validations of a
  worksheet (data bars with a border, axis or solid fill, custom icon sets, rules and lists that read
  another sheet) are written back, and their areas and formulas follow inserted and deleted rows
  and columns. The formulas of all conditional formats and validations now follow edits on the
  sheets they name, and the name a sheet is saved under when Excel would not accept its own;
  validations that read cells of their own sheet, dropped after an edit until now, follow it too. An
  export of a sorted or filtered view (`SaveScope::CurrentView`) keeps the comments, threads
  included, on the rows they were written for; sheets without a sort or filter keep everything in
  such an export. A rule or validation whose cells were deleted, or whose formula cannot be followed,
  is removed whole (never written with a stale reference) and counted in the save warning; other
  worksheet extensions are left out and reported. The interop harness checks the extended rules
  through a LibreOffice round trip.
- Pivot tables. Insert > PivotTable… opens a field list over the selection (the Excel table it is
  in, or the whole sheet for a single cell; a CSV's own header row names the fields): fields go to
  rows, columns or report filters and are summarised as Sum, Count, Average, Min or Max values.
  The summary is computed in one streaming pass on a background thread (memory bounded by the
  number of items and groups, never by the source's size: 3 million rows take about 3.5 s in a
  debug build of the test; progress and Stop in the field list), laid out in Excel's tabular form with
  grand totals, and written into cells on a new sheet or at the active cell as one undo step
  (with the new sheet). Apply changes the layout of an existing pivot; Data > Refresh PivotTable
  recomputes it after the data changed. The pivot tables of an XLSX are kept on save: table
  definitions, cache definitions and records (cache definitions and records byte for byte; the tables' `cacheId`s are renumbered on save and the pivot parts' relationships regenerated, so those are not byte-identical) (records over 16 MB are left out and
  the cache is refreshed by the application that opens the file), the workbook's `pivotCaches`,
  relationships and content types; when rows or columns are inserted or deleted only the pivot's
  `location` and its cache's `worksheetSource` are rewritten (and the cache marked
  `refreshOnLoad`), and a pivot an edit cuts through, or whose source loses its heading row or
  changes its columns, is removed (undoable) and listed in the save warning with the reason; a pivot
  that reads a sheet split into several worksheets on save is not saved, and the split warning
  says so. New
  pivots are saved as pivot table and cache parts (shared items of the fields on an axis, empty
  records, `refreshOnLoad`) that LibreOffice and openpyxl read; the interop harness checks them
  through a LibreOffice round trip.
- Pivot tables, phase 2. Compact and outline layouts besides tabular (new pivots start compact, like
  Excel's), subtotals per field (on the line of the outer item or below its group, and for
  columns), and grand totals that can be left out. Row and column fields sort by label or by the
  totals of a value field (within their outer item), dates group by years, quarters, months and
  days (each unit a field of its own; a CSV's text dates too) and numbers in bins. Values can be
  shown as % of the grand, row or column total, difference from the previous, next or a given
  item, running total and rank; the functions Product, Count Numbers, StdDev, StdDevp, Var and
  Varp are new; value fields have number formats, and the same column can be summarised more than
  once. All of it still comes from one streaming, cancellable background pass: subtotals and
  variances are merges of the groups' summaries. Bins that start at the smallest value are
  known at the end of the pass only, so their distinct numbers count towards the limit of
  4 million groups. The features are written to and read from XLSX, so pivots of a file that use
  them can be changed and refreshed. A file pivot that uses anything else (label or value filters,
  hidden or collapsed items on rows and columns, calculated fields, items grouped by hand,
  custom captions of items, ...) is now always kept read-only; before, refreshing one with
  hidden items or without grand totals would have shown them. Changing or
  refreshing a file pivot keeps its options, PivotTable style, alternative text, and cell and pivot
  chart formats (renumbered for the new items); whatever else of its
  definitions cannot stay is named in the save warning. `GETPIVOTDATA` is not
  part of this.
- Colour emoji in cells, the formula bar and the cell editor, where the system has a colour-bitmap
  emoji font (Noto Color Emoji on Linux, Apple Color Emoji on macOS). egui draws single-colour
  outlines only, so egui lays the emoji out with the font's advance widths (text measurement,
  alignment, wrapping and cursors are unchanged) and the font's PNG bitmaps are painted over the
  empty glyphs, shrunk once to the drawn size and cached as textures (at most six prepared per
  frame; a screenful of cached emoji costs about 0.5 ms in a debug build). The font is
  memory-mapped, not bundled or copied, so no font licence is added to the repository. The colour font claims only the default-emoji characters (`Emoji_Presentation`), so text
  symbols such as `✓ ♥ ‼ ↔` keep their monochrome glyphs and widths, and U+FE0F/U+FE0E/ZWJ take no
  room. Limits of this first version: ZWJ families, skin tones and flags are drawn as their parts
  (people side by side, base plus tone swatch, two letter tiles), not as joined glyphs; a text
  symbol made an emoji by U+FE0F (`❤️`, `✔️`) stays monochrome; Windows keeps the monochrome
  Segoe UI Emoji.
- Charts. The column, bar (clustered, stacked, 100% stacked), line, area, pie and scatter charts
  of an XLSX are read from its drawings and drawn as floating objects over the grid, anchored to
  their cells (they scroll with the sheet, and the sheet scrolls as far as they reach), from the
  cells' current values: a background load reads the series (formula results included) and folds
  series of millions of points into at most 2,048 buckets (count, sum, extremes in order), and the
  layout folds them again into pixel columns, so a frame's cost depends on the chart's size only
  (laying out 4M-point charts stays under 4 ms). Saving as XLSX writes the file's charts back byte
  for byte (drawing anchors, chart parts, style and colour parts); after rows or columns were
  inserted or deleted, only their anchors and series formulas are rewritten, as for other
  anchored objects: they move and resize with their cells, their references grow and shrink like
  Excel's, and a chart whose cells or plotted data were all deleted is removed (undoable) and
  listed in the save warning with the reason. Insert > Column/Bar/Line/Area/Pie/Scatter Chart
  charts the selection the way Excel lays it out (series names from a heading row, categories or
  X values from the first column) and writes standard chart parts that Excel and LibreOffice
  open; a chart is selected with a click and removed with Delete. Charts that cannot be carried
  over (chartex charts, charts with embedded workbooks or user shapes, absolute anchors, shapes
  in the drawing) are still dropped and reported. The interop harness checks the charts with
  openpyxl and through a LibreOffice round trip.
- Screen-reader support through egui's AccessKit integration. The grid is published as a table
  (`Grid` with the sheet's row and column counts) of `Row`s holding `RowHeader`, `ColumnHeader`
  and `Cell` nodes; each cell has its A1 address as name, its formatted text as value, its
  selected state and its merged span, and the grid's active descendant is the active cell, whose
  formula is announced as its description. The name box, formula bar, sheet tabs (a tab list) and
  dialogs (windows) are labelled. Nodes exist only for the visible rows and columns, so the cost
  is independent of the sheet size, and nothing is built while no screen reader is connected.
- On macOS the menus (File, Edit, View, Insert, Format, Data, Window, Help, and an app menu with
  About and Quit) are now the native menu bar at the top of the screen, with the usual Cmd
  shortcuts, Open Recent, and enabled and checked marks that follow the document. Items run the
  same code as the in-window menu, which stays on Windows and Linux. While a cell or the formula
  bar is being edited, Cmd+C/X/V/A/Z reach that text field. In a text field only Open, Save,
  Find, Replace, Go To and Quit run; while a dialog is open only Quit does. Ctrl+Shift+symbol number formats stay
  grid-only shortcuts. Not yet tried on a real Mac (`unverified`); it compiles for
  `aarch64-apple-darwin`.
- `GROUPBY` and `PIVOTBY` group a table by one or more key columns and aggregate its values with
  any function passed by name (`SUM`, `AVERAGE`, `PERCENTOF`, ...) or a `LAMBDA`, and spill the
  result: `field_headers` (detected when omitted), grand totals and subtotals at the bottom or top
  (`total_depth`, `row_total_depth`, `col_total_depth`), `sort_order` by key or value columns
  (several, ascending or descending), `filter_array`, `field_relationship` (hierarchy or table) and,
  for `PERCENTOF`, PIVOTBY's `relative_to`. Several functions can be given with `HSTACK(SUM, MAX)`.
  Blank cells of the result (subtotal keys, empty PIVOTBY intersections) are real blanks
  (`ISBLANK` is TRUE, nothing is saved for them). Two-parameter functions such as `PERCENTOF` build
  their reference values once per reference set, so 200,000 rows in 50,000 groups take well under a
  second.
  The new `PERCENTOF(data_subset, data_all)` is also a worksheet function of its own. Layout details
  Microsoft does not document (generated header labels, PIVOTBY's header rows) are marked
  unverified in the test corpus.
- A worksheet function passed by name as a lambda (`BYROW(A1:B2,MAX)`, `GROUPBY(A2:A9,B2:B9,SUM)`)
  is saved with Excel's `_xleta.` prefix and read back without it, and such formulas loaded from
  a file are recalculated instead of keeping their cached values.
- Saving a sheet of more than 1,048,576 rows as XLSX now splits it into worksheets named `Name`,
  `Name (2)`, `Name (3)`, ... (at most 31 characters, unique in the workbook) instead of failing. A
  CSV opened with a header row repeats the header on every part (1,048,575 data rows each). The
  writer still streams part after part, so memory stays flat. The save dialog names the split ("Sheet1
  has 3,200,000 rows; it will be saved as 4 worksheets") and warns about formulas on a split sheet,
  whose references cannot stay right across worksheets. Comments, conditional formats, validations,
  hyperlinks, tables that do not fit the first worksheet and defined names that reach past it are
  not saved for a split sheet, and formulas of other sheets that refer into it are reported, all in
  the same dialog. A reopened file shows the parts as separate sheets.
- Comments and conditional formatting of an opened XLSX are kept when rows or columns were inserted
  or deleted: comments (and their VML note shapes) move with their cells, conditional-format areas
  follow and the formulas of their rules are rewritten (re-anchored when the area's top-left cell
  was deleted). Comments of deleted cells, rules that lose their areas, that refer to another
  sheet or that read a deleted cell are dropped and listed in the save warning.
- Threaded comments (`xl/threadedComments`, `xl/persons`, their relationships and content types)
  round-trip through XLSX saves; on edited sheets their refs and their legacy-note fallbacks move
  together.
- Data validation and hyperlinks of an opened XLSX are kept when it is saved (external link targets
  as relationships). After rows or columns are inserted or deleted their ranges follow the edit and
  deleted parts go; a validation whose formula refers to cells is dropped then, and listed in the
  save warning.
- External workbook references (`[1]Sheet1!A1`, `[1]Sheet1!A1:B2`, `[1]!Name`, `'[1]My Sheet'!A1`): the
  `externalLink` parts of an XLSX are read, formulas calculate from the cached values, the formula
  bar shows the linked file name (`[Book2.xlsx]Sheet1!A1`) and accepts it when the link exists, and
  saving writes the link parts back unchanged. Structural edits leave such references alone.
- Data > Edit Links: list the links with their status, update their values from the linked
  XLSX/CSV (on request only), change a link's source, or break a link (one undo step).

- 3D references into an external workbook (`=SUM([Book.xlsx]Jan:Mar!A1)`, stored as
  `[1]Jan:Mar!A1`): they parse, calculate from the values cached for each sheet of the span (in the
  linked workbook's tab order, in the functions that take 3D references) and round-trip through
  XLSX. Elsewhere they read `#VALUE!`, as local 3D references do.
- Links no formula or defined name reads any more are dropped: an XLSX save leaves out their
  `externalLink` parts and renumbers `[n]` in the formulas and names, and Data > Edit Links has a
  Remove Unused button (not undoable). Links that a kept validation or conditional format, or a
  formula the engine cannot read, still names are never renumbered.

### Fixed
- The theme and palette colours of an XLSX, which Excel uses for most colours, are shown, and are saved
  as they were: such text, fills and borders lost their colour without a warning. So did rotated and
  shrunk text, the alignments vastgrid has no button for, pattern and gradient fills, dash-dot and
  diagonal borders, superscript, accounting underlines and the protection of cells, which are now kept.
- Column widths of files that do not mark them as set by hand (LibreOffice's) are used. An empty cell
  without a format in a formatted row or column of an XLSX no longer takes the format of that.
- Line breaks of an XLSX part written on Windows no longer end in a carriage return, which was saved as
  `_x000D_`, in formulas too.
- Closing an XLSX with many texts while they are still being read stops the reading at once. It went
  on to the end of the file, using a processor core and memory and keeping the file open.
- The cells of a Ctrl+Shift+Enter array could be changed one by one while the file (or a file just
  saved) was still being read, and cutting or copying the array then pasted it as a dynamic array.
- Save As XLSX of a CSV writes its numbers as numbers. They were written as text, so in Excel `SUM`
  over them was 0, and charts of the reopened document dropped to zero. Every cell the grid reads as a
  number is now a numeric cell with a number format that shows it as the CSV wrote it (thousands
  separators, decimals, percent, currency, brackets, signs, exponents). What would lose digits stays
  text: leading zeros (`00123`), more than 15 significant digits (card numbers, long ids), exponents
  Excel would rewrite (`12E3`); so do dates, cells formatted as Text and cells entered as text. Only
  spaces around a number and a lower-case `e` are not kept. Such saves are also faster and use less memory.
- Formulas, charts and pivot tables on an open CSV read the same cells as numbers, so results do not
  change when the document is saved as XLSX: `SUM` over a CSV column was 0. Numbers whose digits would
  not survive (`00123`) are text to them too. A number format given to a number of a CSV now shows in the
  grid. In a file separated by semicolons, where the comma is usually the decimal sign, numbers with a
  comma (`1,234`) stay text. Files separated by tabs are read with the comma as thousands separator.
- Saving a CSV that has a header row as XLSX moves the references of formulas and defined names down with
  the cells: `=SUM(B1:B3)` was saved unchanged and read the header and the wrong rows. References past
  the last row of a worksheet are no longer written (a range ends at row 1,048,576, others become `#REF!`).
  References in texts, such as `INDIRECT("B1:B4")`, are not moved, and `ROW(B2)` gives the new row when
  it is calculated again.
- The status bar and the column statistics count the numbers `COUNT` and `SUM` count: digits stored as
  text (`00123`, a card number) are no longer added up.
- Text filters (contains, begins with, wildcards) and the quick search also match numbers as the grid
  shows them: `1,000` finds 1000 formatted with a thousands separator, as `1000` does. In-list filters go
  by what the grid shows. A filter so keeps its rows when a CSV is saved as XLSX.
- Copying and filling cells of a CSV keeps as text what formulas read as text: `00123`, `12E3` and, in a
  file separated by semicolons, `1,234` no longer turn into numbers.
- Saving the same workbook twice as XLSX gives the same compressed sheets again: the bytes (not the
  contents) could depend on how the compression threads were scheduled.
- Charts on a CSV plot its numbers: cells that read as numbers (as the grid shows them) were
  plotted as zero.
- A press on a chart, a window or a menu no longer reaches the cells under it (it changed the
  selection, and could fill or edit cells).
- Formula bugs found by fuzzing. Some formulas were written back as text with another meaning or
  that no longer parsed: ranges with spaces around the `:` (`A : B` is now the columns `A:B`, as in
  Excel), a name or sheet that ran together with the operand after the `:` (`Foo: Bar!A1`), `(@A1):B2`
  in the formula bar, intersections with something that is not a reference (`A1 (21)`), and an unquoted
  sheet prefix with a backslash (now a syntax error). A chain of `@` counts towards the nesting limit,
  and a table name starting with 14 or more letters no longer overflows the reference check.
- Paste Special's shortcut (`Ctrl+Alt+V`, `Ctrl+Cmd+V` on macOS) opened a plain paste, because the
  window layer reports it as a paste without a key press; it now opens the dialog. The same applies to
  Strikethrough's `Cmd+Shift+X` on macOS, which could cut instead. Toolbar tooltips and the README show
  the macOS shortcuts where they differ.
- Ordinary formulas of an XLSX file (a plain `<f>`, no dynamic-array flag) are evaluated with
  legacy implicit intersection, as Excel 365 does: `=SUM(H1:H3*2)` in row 7 is `#VALUE!`, not 12.
  The formula bar shows the intersection with `@` (`=SUM(@H1:H3*2)`), copy and fill keep it, and
  saving writes the formula back unchanged (without `@` or `cm`). Typed formulas keep dynamic-array
  semantics; a typed `@` is saved as `_xlfn.SINGLE`.
- Functions now lift a single-value parameter that receives an array, as Excel 365 does:
  `SUM(COUNTIF(A1:A3,D1:D3))`, `SUMIFS`/`MAXIFS`/`MINIFS`/`AVERAGEIF(S)`/`SUMIF`/`COUNTIFS`
  criteria, the `VLOOKUP`/`HLOOKUP` index (`VLOOKUP(1,A1:C3,{2,3},0)`), `RANK`/`RANK.EQ`/
  `RANK.AVG` numbers, and a cell range as the k of `LARGE`/`SMALL`/`PERCENTILE`/`QUARTILE` in
  spilling formulas.

## [0.1.0]

First public version: all v1 engines integrated into the desktop app.

### Added
- CSV/TSV engine (`vg-csv`): memory-mapped reader, delimiter and encoding sniffing, parallel
  quote-correct progressive indexer with a sparse row index, CSV writer, and the `vg-bench`
  data generator and benchmark runner.
- XLSX engine (`vg-xlsx`): streaming columnar reader (shared strings, shared formulas, date
  detection, 1900/1904 date systems) and a constant-memory, schema-ordered writer.
- Excel dates and number formats (`vg-datetime`, `vg-numfmt`): date serials with the 1900 leap-year
  quirk, ECMA-376 number formats, Excel data-entry parsing and coercion rules.
- Formulas (`vg-formula`, `vg-fn`): parser, evaluator with Excel operator semantics and special
  forms, dependency graph with incremental recalculation, about 160 worksheet functions and a
  golden test corpus.
- Query jobs and document layer (`vg-query`, `vg-doc`): external sort, roaring-bitmap filters,
  parallel search, streaming column statistics; edit overlay, undo/redo, formula layer and
  streamed atomic save to CSV/XLSX.
- Desktop app (`vg-app`, binary `vastgrid`): virtualized grid for 100M+ rows with a viewport
  thread, selection, editing, formula bar, find, go to, sort/filter, column statistics panel,
  clipboard as TSV, themes, recent files and drag-and-drop open.
- Release pipeline (`.github/workflows/release.yml`): tag `vX.Y.Z` builds and smoke-tests
  Windows `.msi` + `.zip`, macOS universal `.dmg` + `.zip`, Linux `.AppImage` + `.deb` + `.tar.gz`
  and publishes them with `SHA256SUMS.txt`; `workflow_dispatch` runs the same as a dry run.
- Packaging files under `packaging/`, app icon, `LICENSE-MIT` and `LICENSE-APACHE`.
- Public README, CONTRIBUTING, issue templates and a GitHub Pages site under `docs/`.

[Unreleased]: https://github.com/irrationalpi2008-bot/vastgrid/commits/main
[0.1.0]: https://github.com/irrationalpi2008-bot/vastgrid/commits/main
