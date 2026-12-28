---
layout: default
title: vastgrid
---

# vastgrid

**A fast desktop spreadsheet for huge files.** Open multi-gigabyte CSV and TSV files
near-instantly, scroll through 100 million rows smoothly, read and write XLSX, and use
Excel-compatible formulas, in one small native app for Windows, macOS and Linux.

[Download the latest release](https://github.com/irrationalpi2008-bot/vastgrid/releases/latest) ·
[Source on GitHub](https://github.com/irrationalpi2008-bot/vastgrid) ·
[Report a bug](https://github.com/irrationalpi2008-bot/vastgrid/issues/new/choose)

## How it works

Spreadsheet programs import a CSV: every byte is parsed into in-memory cells before you see the
first row. vastgrid memory-maps the file and reads only the rows on screen. The header and the
first megabyte are parsed immediately; the rest is indexed in parallel in the background while
you scroll, keeping only one byte offset per 128 rows. Sort, filter, search and column statistics
run as cancellable background jobs with bounded memory, and the window never waits on the disk.

Read more in the [architecture notes](https://github.com/irrationalpi2008-bot/vastgrid/blob/main/ARCHITECTURE.md).

## Install

| Platform | Download |
|---|---|
| Windows 10/11 (x64) | `.msi` installer or portable `.zip` |
| macOS 11+ (Apple silicon and Intel) | `.dmg` or `.zip` with `vastgrid.app` |
| Linux x86_64 (glibc 2.35+) | `.AppImage`, `.deb` or `.tar.gz` |

All files are on the [releases page](https://github.com/irrationalpi2008-bot/vastgrid/releases)
together with `SHA256SUMS.txt`. The builds are not code-signed yet; the
[README](https://github.com/irrationalpi2008-bot/vastgrid#install) explains the one-time
Windows SmartScreen and macOS Gatekeeper prompts, and how to build from source.

## Using vastgrid

- **Open** a file with `Ctrl+O` (`Cmd+O` on macOS), drag it onto the window, or run
  `vastgrid FILE`. CSV, TSV and XLSX are supported; CSV delimiter and encoding are detected.
- **Navigate** with the arrow keys, `Page Up`/`Page Down`, `Ctrl+Arrow` to jump to the data edge,
  `Ctrl+G` to go to a cell, or by dragging the scrollbar (a row label follows the thumb).
- **Sort, filter, statistics:** open a column header's menu. Filters take one or two conditions
  (comparisons, contains, begins with, wildcards, blanks, top/bottom N).
- **Find** with `Ctrl+F`; `Enter` jumps to the next hit.
- **Edit** by typing into a cell or the formula bar; start with `=` for a formula. Edits stay in
  memory until you save, and `Ctrl+Z` undoes them.
- **Sheets:** `+` next to the sheet tabs adds one, double-click a tab to rename it, drag it to
  move it, right-click it to duplicate, hide or delete it (also in the Insert, Format and Edit menus). What
  refers to the sheet follows, and `Ctrl+Z` undoes each of these, a deleted sheet included.
- **Charts:** select the cells to plot with their headings and pick a chart type from the
  Insert menu (column, bar, line, area, pie, scatter). Charts float over the sheet, anchored to
  its cells, and show the cells' current values. Drag a chart to move it, or a handle of the
  selected one to resize it (`Esc` cancels); press `Delete` to remove the selected one. Double-click a
  chart, or choose Insert > Edit Chart…, to change its type, titles, legend and the ranges of its
  series (`=Sheet1!$B$2:$B$9`; anything not starting with `=` in a title or name is text). `Ctrl+Z`
  undoes each of these. While the sheet is filtered, charts plot only the rows shown, unless the file
  asks for hidden ones too. Charts of an opened XLSX are shown and saved back.
- **PivotTables:** select the data with its heading row (or one cell of an Excel table, or one cell
  to use the whole sheet) and choose Insert > PivotTable…. In the field list, put fields on rows,
  columns or report filters and tick the ones to summarise, then Create: the summary is computed in the background, even over a multi-gigabyte CSV, and written on
  a new sheet or at the active cell. Change the layout and Apply again, or use Data > Refresh
  PivotTable after the data changed. The field list also sets the report layout (compact, outline,
  tabular), subtotals and grand totals; per row and column field the sort order (by label, or by the
  totals of a value field) and a grouping (dates by years, quarters, months and days; numbers in
  bins); and per value field the function (Sum, Count, Average, Max, Min, Product, Count Numbers,
  StdDev, StdDevp, Var, Varp), "show values as" (% of the grand, row or column total, difference
  from, running total, rank) and the number format. Pivot tables of an opened XLSX are kept and
  saved back; those that use only these features can be changed and refreshed too.
- **Save** as CSV (`Ctrl+S`) or as an Excel workbook from the File menu. Numbers of a CSV become
  numbers of the workbook, shown as they were; `00123`, dates and numbers of more than 15 digits stay text.

The full shortcut table is in the
[README](https://github.com/irrationalpi2008-bot/vastgrid#keyboard-shortcuts).

## Excel compatibility

Excel's behaviour is the specification: operator precedence and coercion, error propagation,
15-significant-digit comparison and display, the 1900 date system with its leap-year quirk,
ECMA-376 number formats, and about 430 worksheet functions. Cases that have not yet been confirmed against a
real Excel are marked `unverified` in the test corpus. Dynamic arrays (spill), `LET`/`LAMBDA`,
`GROUPBY`/`PIVOTBY` (with `PERCENTOF`), defined names, Excel tables with structured references,
3D references (`SUM(Sheet1:Sheet3!A1)`) and external-workbook references, 3D ones included
(`SUM([Book.xlsx]Jan:Mar!A1)`; calculated from the values cached in the file, refreshed on request
with Data > Edit Links) are supported. A save drops the links no formula or defined name reads any
more (Edit Links > Remove Unused does it at once). Not supported: `GETPIVOTDATA`,
`WEBSERVICE`, `IMAGE` and the `CUBE*` functions.

## Roadmap

Done: find and replace, fill, insert/delete rows and columns with reference updates, adding,
renaming, moving, hiding and deleting sheets with everything that refers to them, dynamic
arrays and `LET`/`LAMBDA`, formula pivots with `GROUPBY` and `PIVOTBY` (totals, subtotals, sorting,
filtering, `PERCENTOF`), defined names, Excel tables and structured references, a warning before
an XLSX save drops unsupported content (comments, threaded comments, conditional formatting,
data validation and hyperlinks are kept and follow inserted or deleted rows and columns; so are frozen
panes, zoom, tab colours, row heights, hidden and grouped rows and columns, a sheet's AutoFilter, page setup, headers and footers and page breaks, and the
extended rules of newer Excel versions (data bars with borders and axes, custom icon sets, rules and
lists that read another sheet), and formulas of formats and validations follow edits on every sheet
they name; a rule whose cells are deleted is removed and counted in the save warning; exporting a
sorted or filtered view keeps each comment on its row), charts
(column and bar, clustered and stacked, line, area, pie and scatter charts of an XLSX are kept
unchanged on save, drawn over the grid from the cells' live values, and follow inserted or deleted
rows and columns; a chart whose cells or data are all deleted is removed and named in the save
warning; new charts are inserted from a selection; charts are moved, resized and edited (type, series
ranges, titles, legend) with undo, patching only what changed in a file's chart; the file's series
colours, axis titles, combination charts and secondary axes are drawn, also on sorted and filtered
sheets; series of millions of points are folded so a
frame stays within budget), pivot tables (those of an XLSX are kept on save with their caches and
records, follow inserted or deleted rows and columns, and are removed and named in the save
warning when an edit cuts through one or through its source's columns; new ones are inserted from
a range, a table or a CSV, with rows, columns, report filters, Excel's eleven summary functions,
compact, outline and tabular layouts, subtotals, sorting, grouped dates and numbers, "show values
as" and number formats, computed in one streaming background pass, refreshed on request, and saved as pivot parts that
Excel and LibreOffice open), saving a
sheet of more than 1,048,576 rows as several XLSX worksheets (with a confirmation naming the split,
and the header row repeated on every part), fallback fonts for CJK and emoji (emoji in colour where the system has a colour emoji font: Noto Color Emoji on Linux, Apple Color Emoji on macOS), and screen-reader support through AccessKit (VoiceOver, NVDA,
JAWS, Orca): the grid is a table with the sheet's row and column counts, the visible cells carry
their address, formatted value and selection state, the active cell also announces its formula,
and column and row headers, the name box, formula bar, sheet tabs and dialogs are labelled. Only
the visible cells publish nodes, so a sheet of millions of rows costs no more than a small one.

Still open:
- Moving or copying a sheet to another workbook.
- Rejoining the worksheets of a split save when the file is reopened (each part opens as its own
  sheet); keeping formula references, defined names, comments and conditional formats correct
  across the parts of a split sheet (they are reported and left out today).
- Colour emoji on Windows (Segoe UI Emoji is a layered COLR font, drawn in
  one colour there) and joined ZWJ/flag/skin-tone glyphs (they are drawn as their parts); screen-reader announcements of whole selected ranges
  (the active cell is announced, other selected cells are only marked as selected).
- Pivot tables, next: `GETPIVOTDATA`; label and value filters and hidden items on row and column
  fields, collapsed items, calculated fields and items, items grouped by hand, days grouped by a
  number of days, hours, minutes and seconds, the remaining "show values as" calculations (a file
  pivot that uses any of these is kept but cannot be changed or refreshed), start and end of a
  grouping in the field list, slicers, refresh when the file opens; date labels of ungrouped date
  fields (they show as serial numbers); pivots on a sorted or filtered sheet and on a sheet split
  into several worksheets (they are not saved).
- Charts, phase 3: editing formatting (colours, fonts, axis scales, data labels) and building a
  combination chart from an ordinary one; drawing chart styles, data labels, trend lines, the lines of
  scatter charts and axis scales set in the file; the remaining chart types (radar, stock, surface and
  others are kept but shown as a placeholder); inserting a chart on a sorted sheet; rows and columns
  hidden in the file (vastgrid shows, and plots, them); charts on a sheet split into several
  worksheets (they are not saved).
- Code-signed and notarized builds: the release workflow supports them, but they stay off until
  the maintainer adds certificates (see [Code signing](signing.md)).

## Benchmarks

Benchmarks are produced by [`vg-bench`](https://github.com/irrationalpi2008-bot/vastgrid/tree/main/crates/vg-bench);
results are in the README's
[Benchmarks section](https://github.com/irrationalpi2008-bot/vastgrid#benchmarks).

## For contributors and maintainers

- [Contributing guide](https://github.com/irrationalpi2008-bot/vastgrid/blob/main/CONTRIBUTING.md)
- [Releasing](releasing.md)
- [Code signing and notarization](signing.md)
- [Changelog](https://github.com/irrationalpi2008-bot/vastgrid/blob/main/CHANGELOG.md)

vastgrid is licensed under MIT OR Apache-2.0. It is not affiliated with Microsoft; "Excel" is used
only to describe compatibility.
