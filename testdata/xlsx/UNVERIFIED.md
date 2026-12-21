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
