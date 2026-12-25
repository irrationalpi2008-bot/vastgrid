# Reader/writer behaviours not yet verified against Excel

Each item is a decision made without an Excel-authored fixture (AGENTS.md rule 8). Replace
`unverified` with `verified (file)` once an Excel file in `excel/` confirms it.

- unverified: `<t>` text without `xml:space="preserve"` keeps its leading/trailing whitespace
  (the reader never trims; LibreOffice and openpyxl behave the same).
- unverified: a `cellXfs` entry with `applyNumberFormat="0"` takes its number format from its
  `cellStyleXfs` parent (`xfId`); when the attribute is absent the xf's own `numFmtId` applies.
- unverified: `t="d"` ISO 8601 cells ignore a time-zone suffix (`Z`, `+01:00`) and store the
  wall-clock value as a serial in the workbook's date system.
- unverified: an `<f t="array">` range exposes its formula text only on the master (top-left)
  cell; the other cells of the range expose their cached values only.
- unverified: a cell whose `<v>` does not parse as a number (`t="n"`) is loaded as text instead of
  being rejected.
- unverified: text longer than 32,767 UTF-16 code units is kept on read (with a warning) and
  truncated to 32,767 code units on write.
- unverified: Excel opens writer output that has no theme part and no `calcChain` without a
  repair prompt (to be confirmed by the Phase 2 conformance job).
- unverified: the writer's `_xlfn.` table (src/shift.rs `XLFN`) assumes `PY` takes the double
  prefix `_xlfn._xlws.` like FILTER and SORT, that COPILOT, DETECTLANGUAGE and TRANSLATE take
  `_xlfn.`, and that `ISO.CEILING` takes none.
- unverified: LET/LAMBDA parameter names are stored with `_xlpm.` and kept verbatim on read.
  A formula typed without `_xlpm.` (`LET(x,2,x*3)`) is written as `_xlfn.LET(x,2,x*3)`, which
  Excel may reject; adding `_xlpm.` needs a parse of the parameter lists.
- unverified: cells with a malformed reference, cells outside the grid and the unreferenced
  cells of a row with a bad `r` are skipped with a warning (Excel offers to repair the file).
- unverified: shared-formula dependents that appear before their master are linked once the
  whole sheet has been read.
- not Excel behaviour (vastgrid policy, no Excel equivalent): when the workbook memory budget
  (`ReadOptions::memory_budget`, default 2 GiB) is reached, a sheet stops loading at a row-batch
  boundary, sheets opened afterwards load no rows, and the loss is reported through
  `warnings()` / `dropped_on_save()`. Excel instead refuses to open or reports "not enough
  memory"; there is nothing to verify against Excel here.
- unverified (`external_link.xlsx`, hand-made, not Excel-authored): an external link's cached
  `<sheetData>` holds only the cells Excel last needed; cells it does not hold read as empty
  here (Excel may keep the formula's old cached value or show `#REF!` once the source file is
  gone). Typing `[Book2.xlsx]Sheet1!A1` is accepted only when the workbook already has a link
  to a file of that name; Excel would create the link and read the file.
- unverified: external links are written back byte for byte, part and relationships, in file
  order, so `[n]` in formulas keeps its meaning; a link part that cannot be read (missing,
  over 16 MiB, beyond 512 links) is replaced by an empty link so the numbering holds.
- unverified: an array read from an external link is built only up to 1,048,576 cells (whole
  columns and rows reach as far as the cached cells do); a larger range reads `#REF!`, even
  for SUM/COUNT-style functions that could fold it sparsely. Excel has no such limit, but a
  cache holds only the cells Excel last needed, so ranges that big are not expected.
- unverified: a link target on a network (`\\host\share`, `file://host/...`) is not looked at
  until the user confirms an update, and Edit Links shows the path an update would read. Excel
  stats the file when the dialog opens.
- unverified: a bare file name in the formula bar for a name in another workbook
  (`Book2.xlsx!Rate`) is not accepted; vastgrid shows `'C:\dir\Book2.xlsx'!Rate` (with a folder)
  or `[Book2.xlsx]!Rate`, because a local sheet may itself be called `Book2.xlsx`.
- unverified: Excel opens a generated pivot table (cache definition with `refreshOnLoad`, an empty
  records part, `sharedItems` only for fields on an axis or filter, tabular layout with
  `defaultSubtotal="0"`) without a repair prompt and lays it out as the cells vastgrid wrote
  (LibreOffice and openpyxl read it; `testdata/xlsx/pivots.xlsx` is hand-made, not Excel-authored).
- unverified: pivot items group text without regard to case (the first spelling seen is shown) and
  sort numbers, text, logicals, errors, blank last; an empty group shows a blank cell, Sum over a
  group with values but no numbers shows 0, Average #DIV/0!, Min and Max 0, and an error in the
  values shows that error except for Count.
- unverified: report filters show `(All)`, the single item shown, or `(Multiple Items)`.
- unverified (all pivot layouts below; LibreOffice computes the same cells where the interop corpus
  has them, no Excel-authored file confirms them): labels `Row Labels`, `Column Labels`,
  `East Total`, `East Sum of Sales` (column subtotal of several values), `Total Sum of Sales`; a
  second `Sum of Sales` is `Sum of Sales2`; Count Numbers is captioned `Count of ...`.
- unverified: pivot items sorted descending or by value keep `(blank)` last when sorted by label;
  sorted by value, items without a number come last and equal totals stay in label order.
- unverified: Product, Count Numbers and the variances of a group without numbers show 0, 0 and
  #DIV/0!; an error in the values does not affect Count Numbers.
- unverified: "show values as": a blank intersection counts as 0 in percentages (0.00%) and
  differences; a zero total gives #DIV/0!; "difference from" is blank for the base item itself, for
  the first (last) item of previous (next) and for totals over the base field, which also have no
  running total or rank; previous and next are the neighbours shown under the same outer item; a
  base field or item that is not in the table gives #N/A; running totals of averages add up the
  averages; equal values share a rank and the next rank follows without a gap.
- unverified: numbers group from the smallest value when no start is given; the last bin is the one
  holding the end value and the label after it is `>` and its upper edge (`>68`); bins of whole
  numbers read `18-27`, others `0-0.1` with the lower edge included; a bin of width 1 shows its
  number; blank cells are a `(blank)` item last (written as `<m/>` in `groupItems`), and text in
  the column is an error.
- unverified: dates group to `Qtr1`, `Jan`, `1-Jan` and the year as text; the automatic end is the day
  after the last date, a given end includes its whole day; the parent fields are named `Years`,
  `Quarters`, `Months` (newer versions of Excel say `Years (Date)`); `fieldGroup par` is the
  highest number of the fields made for the column.
- unverified: `baseItem` counts the cache's items (LibreOffice reads it so); a file pivot where that
  differs from the field's own order is left read-only. `item`, `rowItems` and `colItems` count
  the pivot field's items. `colItems` of the grand total hold the value field in `<x v>`.
- unverified: Excel accepts ranks as `x14:dataField pivotShowAs` in the data field's `extLst` (LibreOffice
  ignores it and shows the summary) and sorting by value as an `autoSortScope` with one reference.
- unverified: `<x v>` in the references of pivot `<formats>` and `<chartFormats>` counts the pivot field's
  items; after a refresh they are renumbered by item text, and formats tied to a changed layout are dropped.
- unverified: edited charts (`src/chart_patch.rs`) open in Excel without a repair prompt after a
  type change (label positions, error bars and `extLst` of the series are dropped, axes converted);
  checked with LibreOffice and openpyxl only.
- unverified: a chart part without `<c:plotVisOnly>` does not plot hidden rows (the schema's default),
  and with `plotVisOnly` 0 under a filter and a sort the hidden rows keep their places among the
  plotted points while the shown ones are reordered.
- unverified: a series whose cells are all in hidden rows is left out of the legend as well.
- unverified: after rows or columns move on a sheet that a conditional format or validation reads, a
  relative reference in its formula follows the cell it means for the top-left cell of the area (one
  formula serves the whole area, so rows inserted in the middle of the other sheet's range are not
  told apart per cell).
- unverified: a conditional format or validation whose formula refers to a deleted cell is removed
  and reported; Excel keeps it with `#REF!`.
- unverified: a 3D reference in such a formula stays as it is when one of its sheets is edited, as in
  a cell formula.
- unverified: an extended (x14) conditional format is written with the prefixes `x14` and `xm`, without
  its revision ids (`xr:uid`) and, reported, settings this version does not know and nested `extLst`s, in the `<extLst>` of the worksheet; an extended rule
  without a priority is taken for the other half of the plain data bar that names its `id`, and the
  two are kept or dropped together.
- not Excel behaviour (vastgrid policy): in an export of a sorted or filtered view, comments below the
  data stay the same distance below it.
- unverified: the number formats given to a CSV's numbers for rarer notations (`+0;-0`, `0.0;-0.0;-0.0`
  for `-0.0`, `.00`, `0.`, `0E-0`, `$0;$-0;$-0`) show them in Excel as they do in vastgrid.
