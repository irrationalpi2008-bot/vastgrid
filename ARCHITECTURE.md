# vastgrid architecture

Open-source, cross-platform (Windows, macOS, Linux) desktop spreadsheet in Rust. Opens multi-GB CSV/TSV (100M+ rows) near-instantly with smooth 60 fps scrolling and low RAM, opens/saves XLSX, and behaves like Excel for formulas, dates and number formats. No Electron, no webview, one small binary (target under 10 MB stripped).

v1: open CSV/TSV/XLSX, virtualized grid, sort/filter/search, column stats, basic cell editing with undo, Excel-compatible formulas (about 430 functions, dynamic arrays with spill, LET/LAMBDA, date serials, number formats), save CSV/XLSX.
Later: pivot tables (`vg-pivot`), depending only on `vg-core`. Charts are layered like everything else: the model (`vg_core::Chart`, `ChartValues`) in `vg-core`, reading and writing the drawing and chart parts in `vg-xlsx` (`chart.rs`), the document's chart list in `vg-doc` (`charts.rs`), loading with downsampling and layout into paint primitives in `vg-grid` (`chart.rs`), painting in `vg-app` (`chart_view.rs`).

## 1. Principles

1. The file on disk is the database. CSV is memory-mapped and never copied or fully parsed; derived state (index, sort permutation, filter bitmap) is small and sparse.
2. The UI thread never touches disk, never waits on a job and never allocates per frame in steady state. A dedicated viewport thread performs every read that can page-fault.
3. Everything long-running is a cancellable job with progress, a `Notifier` wake-up and bounded memory.
4. Excel behaviour is the spec. LibreOffice is only a cheap differential oracle; Excel-authored fixtures in `testdata/` are ground truth.
5. Opening a CSV is lossless: no date/number auto-conversion, no leading-zero loss, cells starting with `= + - @` stay text. Typed edits use Excel entry rules.
6. Parallel agents only collide at `vg-core`. Cross-crate types live there and nowhere else; every other boundary is a trait declared in the stubs.

## 2. Git and cloud workflow (do this first, one human or one agent)

The dev machine is low-RAM: never build the whole workspace there. Locally only `CARGO_BUILD_JOBS=2 cargo check -p <crate>` / `cargo test -p <crate>`. Everything heavy runs in GitHub Actions.

Bootstrap (the stub workspace already passes check, clippy and the core contract tests):

```
cd vastgrid
git init -b main
cargo fmt --all                       # stubs are valid but not rustfmt-normalised
cargo check --workspace && cargo test -p vg-core
git add -A && git commit -m "Workspace skeleton: frozen interfaces and CI"
gh repo create vastgrid --public --source=. --push     # use --private to start closed
# main protection (ruleset): require PR, required status check `ci-ok`, linear history, merge queue.
# Fix the placeholder OWNER in docs; add CODEOWNERS once real team handles exist (path ownership is
# already enforced by the CI `ownership` job via .github/wp-paths.txt).
```

Cloud agents: one per work package (section 9), branch `wp/<id>` (for example `wp/wp1-csv`), one PR each, merged through the merge queue once `ci-ok` is green. Each agent receives the brief verbatim from the work-package list plus `AGENTS.md`. Merge order is not strict because stubs compile from minute zero; recommended: WP3 early PR (vg-datetime) first, then whichever finishes.

CI (all in `.github/workflows/`):
- `ci.yml`: ownership guard (wp/* PRs may only touch their owned paths), `cargo fmt --check`, clippy `-D warnings` and tests on ubuntu/windows/macos with Swatinem/rust-cache, vg-app job (xvfb on Linux), aggregate `ci-ok` required check.
- `bench.yml` (nightly + `perf` label): `vg-bench gen` streams a seeded 5 GB file onto the runner disk (nothing stored in git), `vg-bench run` emits JSON, github-action-benchmark alerts and fails at +10%. Soft-fail until WP1 lands.
- `fuzz.yml` (nightly): runs every `crates/*/fuzz` cargo-fuzz target (csv indexer, xlsx reader, formula parser, numfmt).
- Phase 2 additions (lead): `conformance.yml` (Docker with LibreOffice headless + python openpyxl + xmllint: XSD validation of every writer output part, load-and-diff, formula golden corpus and LO differential with `known-excel-diffs.toml`), `release.yml` via cargo-dist on tag (Windows zip/msi, macOS universal tar/dmg, Linux tar.gz/AppImage built on an old-glibc image), cargo-deny + cargo-audit, cargo-llvm-cov, egui_kittest screenshot tests under xvfb.
- `dependabot.yml` weekly for cargo and actions.

## 3. Crate graph (dependency direction, all path deps pinned in the root `[workspace.dependencies]`)

```
vg-datetime            (no deps)                     WP3
vg-core                -> datetime                   lead (frozen); coerce.rs owned by WP3
vg-numfmt              -> core, datetime             WP3
vg-csv                 -> core                       WP1   (memmap2, memchr, rayon, simdutf8, encoding_rs, crossbeam-channel, parking_lot)
vg-bench (dev only)    -> core, csv                  WP1   (criterion; later also doc)
vg-xlsx                -> core, numfmt               WP2   (zip, quick-xml, itoa, ryu, fast-float2, tempfile, memmap2)
vg-formula             -> core, datetime, numfmt     WP4   (rustc-hash, smallvec, hashbrown, rayon)
vg-fn                  -> core, datetime, numfmt     WP4   (libm)
vg-query               -> core                       WP5   (rayon, roaring, aho-corasick, memchr, tempfile, memmap2)
vg-doc                 -> core, numfmt, csv, xlsx, formula, fn, query     WP5
vg-grid (headless)     -> core                       WP6
vg-app (bin vastgrid)  -> core, doc, grid            WP6   (eframe/egui glow, rfd, directories)
```

`vg-core` has zero external dependencies (so the whole stub workspace compiles in under a second). vg-formula and vg-fn never depend on each other: they meet only through `vg_core::Registry`, `FnSpec`, `EvalCtx`. vg-grid and vg-app never see files, overlays or formulas: they meet vg-doc only through `vg_core::GridModel`. vg-xlsx does not depend on vg-formula (it carries a small private reference shifter for shared formulas; Phase 2 swaps it for `vg_formula::shift_formula`).

## 4. Frozen contracts (vg-core; changes only via an "API change" PR touching only vg-core)

- Addressing: `Row = u64`, `Col = u32` (0-based), `CellRef`, `CellRange` (inclusive), `SheetId`, `SheetRange`, `col_name`, `parse_a1`.
- Values: `Value { Empty, Number(f64), Bool, Text(Arc<str>), Error(ErrorKind), Array(Arc<ArrayVal>) }` (owned: edits, formulas, stats); `Raw<'a>` (borrowed zero-copy cell from a source); full `ErrorKind` set with `as_str/parse/error_type_code`.
- Sources: `TableSource` (one sheet, read-only): `info()` (rows so far, `rows_exact`, `done` = the source will not grow any more even if incomplete, progress), `header`, `col_hint`, zero-copy window `read(rows, cols, visitor)`, sequential `scan_col` (cancellable), `partition(n)` for rayon, `anchor_to_row/row_to_anchor` (`RowAnchor::{Row, Byte}` for byte-anchored scrolling while a CSV indexes), optional `formula`, `array_formula` (`ArrayFormula` range + `dynamic` flag on the anchor cell), `for_each_formula` (cheap enumeration; `None` = probe `formula`), `style`, `byte_search`. `WorkbookSource` (multi-sheet, styles, props, defined names, `dropped_on_save`).
- Writing: `SheetFeed` (name, cols, rows, header, `for_each_row` streaming `OutCell { value, formula, style, array }` (build with `OutCell::new`)), `Eol`.
- Views: `RowMap { Identity(n) | Mapped(Arc<dyn RowIndex>) }`, `RowIndex { len, get(view)->source, position(source)->view }`. vg-query supplies roaring-bitmap and mmapped-permutation implementations.
- Jobs: `Cancel`, `Notifier`, `JobCtl` (cancel + progress), `JobHandle<T>` (std thread, `spawn/try_take/wait/cancel`), `Progress`.
- Formula plumbing: `CellProvider` (values as seen by formulas; `scan` visits non-empty cells), `EvalCtx` (what functions see), `Registry/FnSpec/FnImpl/Arg/CallCtx/FnFlags`, `Locale` (en-US only). Special forms (IF, IFS, IFERROR, IFNA, CHOOSE, SWITCH) are evaluated by vg-formula because they need lazy arguments; vg-fn must not register them.
- Shared algorithm parameter/result types: `Pred`, `SortKey`, `SearchQuery`, `ColumnStats`, `RangeSummary`, `HistBin`.
- UI model: `GridModel` (`shape`, `epoch`, `fetch` into a `CellWindow` text arena, `edit_text`, `row_at_fraction`), `CellFlags`, `DisplayCell`.
- Test double: `MemTable` (real implementation; `synthetic(rows, cols)`), used by every crate's tests.
- Real (not stubbed) in the skeleton and covered by `crates/vg-core/tests/contract.rs`: addressing, MemTable, JobHandle/Cancel, RowMap, Registry, CellWindow, baseline coerce.

## 5. Data model

CSV/TSV (`vg-csv`):
- `memmap2` read-only map shared by the indexer, viewport thread and search. UTF-8 is zero-copy (BOM skipped); UTF-16/legacy code pages are transcoded once with `encoding_rs` into a temp UTF-8 file that is then mapped.
- Sparse row index: one u64 byte offset per 128 records (about 6-12 MB for 100M rows), published progressively. Random access = checkpoint lookup + at most 127 quote-aware record skips.
- Quote-correct parallel indexing without speculation: pass A counts quote bytes per 8-16 MB chunk (memchr SIMD) and prefix-XORs parity to get each chunk's entry state; pass B scans chunks with the known state. Chunks without any quote take a pure `memchr('\n')` path. Pass B verifies the parity chain; on disagreement (stray quotes) it falls back to a lenient sequential scan and raises a warning. Optional AVX2/NEON/PCLMUL block scanner is a stretch goal behind runtime dispatch with a scalar fallback differential-tested on every OS.
- Progressive availability: `open()` parses header + first ~1 MB synchronously (first paint in milliseconds). `info().rows` grows with `rows_exact=false`; rows are labelled `~` and scrolling uses `RowAnchor::Byte` until the index finishes, then switches to exact rows.
- Cells are `Raw::Text` borrowed from the map (owned only to unescape `""` or repair invalid UTF-8); numbers are parsed only when a consumer needs them.

XLSX (`vg-xlsx`): the zip is compressed so it cannot be mapped. The reader streams sheet XML (quick-xml) once into a per-sheet columnar store (typed 8-byte tagged cells, interned shared strings, sparse formula side table, per-cell xf ids, run-length blank rows; about 12-16 B per populated cell, all in memory; an opt-in, off-by-default workbook-wide memory budget stops loading at a row boundary and reports the truncation instead of failing). It implements `TableSource` so everything downstream is format-agnostic. Rows become readable progressively. Capped by the format at 1,048,576 rows.

Document layers (`vg-doc`; nothing mutates the source): source -> axis maps -> sparse edit overlay -> formula layer -> view -> display.
- Coordinates. Overlay keys, formula blocks, the formula engine and views all use LOGICAL (document) row and column indices. Logical equals source until rows or columns are inserted or deleted in the middle; from then on the `Overlay` carries `rows_map` and `cols_map` (`Option<Arc<AxisMap>>`, `None` = identity). An `AxisMap` is a piecewise list of `Seg { start, len, src }` (a handful of segments per structural edit; `src = None` is an inserted blank run). Source indices increase with logical ones (only inserts and deletes, never moves), so the inverse is a binary search and reads translate segment by segment with no per-cell lookup; with both maps absent every read takes the original zero-overhead path. The row map is closed (the row count is final once a row edit is allowed); the column map is open-ended (an identity tail) because a CSV widens lazily as longer records are read.
- Overlay: `FxHashMap<(logical row, col), CellEdit>` plus per-cell and whole-column number formats and `appended` (rows below the source-backed rows that exist only in the overlay). Edits survive sort/filter because sort/filter are views over logical rows. `LogicalTable` is an immutable snapshot (source + overlay + maps) implementing `TableSource`, so query jobs, the formula provider and the save feed see the document as the user does.
- Spills: values of dynamic-array spill cells live in `Overlay::spill` as `Arc<SpillCells>` (map, extent, lazily built lookup index). They are derived state: refreshed by the recalculation write-back from the formula engine, never part of an undo command and never an edit; a user edit at the same key wins, and the formula provider cannot see them (a spill must not block itself). The `Arc` is shared copy-on-write between overlay snapshots, so ordinary edits never copy or re-index it. A blocked spill shows `#SPILL!`.
- Structural edits (`structure.rs`): insert/delete rows and columns update the axis maps and re-key every logical-keyed piece of state (overlay cells, formats, appended rows, formula blocks), rewrite formula references as Excel does (`#REF!` for deleted targets; overlay formulas, formula blocks, source formulas found by a background scan of XLSX sources, and defined names), then re-synchronise the formula engine. Refused (`DocError::Unsupported`) while sorted/filtered, while loading or saving, and past the last engine row or column XFD. Each edit is one undo step (`Command::Structure`) holding a small invertible delta per touched sheet (axis maps before/after, removed cells, rewritten formulas, block changes), so its size follows what the edit changed.
- Formula layer: `Engine` with sparse formula cells and formula blocks (virtual calculated columns), dynamic-array (spill) semantics for formulas the user enters, LET/LAMBDA, workbook defined names (`Engine::set_names`: workbook- and sheet-scoped, references, constants, formulas and LAMBDAs; the document hands them over at open and after structural edits, see `vg-formula/src/names.rs`). View: `RowMap`, composable (filter then sort). Display: numfmt on visible cells only. Undo/redo is a command log (`Cells`, `Block`, `ColFmt`, `Structure`, `Group`).
- Document operations built on the overlay: find/replace (background jobs over a sheet or the workbook, Values or Formulas look-in, Excel wildcards), clipboard (`Clipboard` snapshot, TSV and HTML flavours, paste modes All/Values/Formulas/Formats, reference adjustment), fill down/right and fill series.

Derived state: filter = roaring bitmap (select/rank give view<->source); sort = external parallel merge sort of (order-preserving key, row) runs spilled to temp files, merged into an mmapped u32 (u64 if rows >= 2^32) permutation file, so RAM stays around 150 MB; filter-then-sort chains by passing the previous `RowMap` as `base`.

Save: stream `SheetFeed` (source + overlay + view + computed formula values) to `<target>.tmp`, then atomic rename. Windows cannot replace a mapped file: drop the map, rename, remap and re-index. Whole-file raw copy when nothing changed; per-range byte-copy of unmodified CSV regions is a v1.1 optimisation. XLSX over 1,048,576 rows: the dialog names the split into worksheets (`Name`, `Name (2)`, ...; the header row repeated on each part), then the writer streams the parts one after the other.

## 6. Performance strategy

Targets (CI-gated by `vg-bench`): first paint of a 5 GB CSV under 100 ms (warm); full index 2-4 GB/s warm (5 GB in under 8 s); 60+ fps with frame CPU under 4 ms; heap under 200 MB while browsing; sort of 100M rows seconds-to-minutes with progress and cancel, bounded RAM; binary under 10 MB.

- UI isolation: `vg-grid::ViewportService` is the only caller of `GridModel::fetch`; requests are generation-tagged; stale `CellWindow`s are drawn until fresh ones arrive; prefetch visible +/- 2 pages. Display strings live in one arena per window; egui galleys are cached. Repaint is event-driven (`Notifier::wake` capped to about 30 Hz while jobs run).
- Scrolling: position is `(first_row: u64, y_off: f32)`; custom scrollbar maps thumb fraction to row (or byte anchor while indexing). egui `ScrollArea`/`TableBuilder` are not used (f32 pixel offsets break above about 16.7M px; 100M rows x 20 px = 2e9 px).
- Parallelism: rayon pool sized cores-1 at lower priority than UI/viewport threads; jobs are chunked (4-16 MB or 256K rows) and check `JobCtl::check()` at chunk boundaries; a new sort/filter/search/stats supersedes the old one.
- Search: memmem/aho-corasick directly on the mmap in parallel chunks (ASCII case-fold), byte offset -> row via binary search over checkpoints plus local scan, hits streamed (first hit in milliseconds).
- Stats: one pass, mergeable accumulators (Welford/Chan, HyperLogLog, t-digest-style quantiles, Misra-Gries top-k, fixed-bin histogram).
- Formulas: viewport-pull evaluation, time-budgeted recalc slices (about 8 ms), whole-column refs clamped to used range, range aggregates via `CellProvider::scan` (parallel typed column scans inside the provider), formula blocks evaluated lazily per row (virtual calculated column over 100M rows costs O(1) memory).
- Build/size: no tokio, serde, chrono or regex crates in core paths; glow instead of wgpu; release profile lto=fat, codegen-units=1, panic=abort, strip. Dev profile optimises dependencies (opt-level 2) so SIMD/mmap code is usable while iterating on a low-RAM box.

## 7. Excel fidelity rules (each becomes a golden case; unverified-against-Excel cases are marked `unverified`)

Values and errors: no Inf/NaN reaches a cell (overflow, 0^0, negative base with fractional exponent give #NUM!; x/0 gives #DIV/0!); -0 normalises to 0; denormals flush to 0. Errors propagate left to right (first error wins) except in IFERROR/IFNA/ISERROR/AGGREGATE. Empty is 0 in arithmetic, "" in concatenation, FALSE in boolean context; ISBLANK is true only for truly empty cells.
Syntax: `-2^2 = 4` (unary minus binds tighter than ^), `2^3^2 = 64` (^ left-associative), postfix `%`, reference operators `:` space `,` bind tightest, `&` below `+ -`, comparisons lowest; A1 refs, whole-column/row ranges, quoted sheet names with `''`, error literals, array constants `{1,2;3,4}`, omitted args `IF(A1,,2)`; formula length 8,192, 255 args, 64 nesting levels.
Coercion: text to number in arithmetic ("3"+1 = 4, "abc"+1 = #VALUE!); SUM/AVERAGE/MIN/MAX ignore text and booleans inside range/array arguments but coerce them when typed directly (`SUM("3",TRUE) = 4`); COUNT counts numbers only; comparison order Number < Text < Bool, text case-insensitive, no cross-type errors; numeric equality at 15 significant digits (`0.1+0.2=0.3` TRUE); a final +/- result within about 1e-15 relative of zero snaps to 0; display and TEXT use 15 significant digits.
Rounding: ROUND/ROUNDUP/ROUNDDOWN/FIXED/TEXT round half away from zero on the 15-digit decimal representation (`ROUND(2.675,2) = 2.68`). SUM is plain sequential f64 accumulation in row-major order. Transcendentals via `libm` for cross-OS bit-identical results. MOD takes the divisor's sign; INT floors.
Text: LEN/LEFT/MID/FIND count UTF-16 code units (an emoji has length 2); 32,767 character limit; FIND is literal/case-sensitive; SEARCH and *IF criteria support `? * ~` wildcards; criteria grammar (`">=5"`, `"<>x"`, `"a*"`) and numeric-text matching.
Lookups: exact match linear and case-insensitive with wildcards; approximate match (MATCH 1/-1, VLOOKUP/HLOOKUP TRUE, LOOKUP) uses Excel's binary search so results on unsorted data match Excel's quirks; XLOOKUP/XMATCH with all match and search modes.
Dates (`vg-datetime`): 1900 system with the fake leap day (serial 60 = 1900-02-29, serial 0 = "1/0/1900", serial >= 61 is 1899-12-30 + n, shifted weekdays below 61), 1904 system via workbook flag, time as fraction rounded to the millisecond, range 1900-01-01..9999-12-31; DATE rolls over months/days and maps years 0-1899 to +1900; two-digit year pivot 30; EDATE/EOMONTH clamp the day; DATEDIF incl. the "MD" quirk; WEEKDAY types 1-3 and 11-17; WEEKNUM types 1, 2, 11-17, 21; NETWORKDAYS(.INTL)/WORKDAY(.INTL) with holidays and weekend masks; YEARFRAC bases 0-4; DAYS360 US/EU.
Number formats (`vg-numfmt`, ECMA-376 18.8.31): sections `pos;neg;zero;text`, conditions `[>100]`, colours, `[$-409]` tags, literals, `_x` and `*x`, `0 # ?` placeholders, thousands separators and scaling commas, `%`, `E+00`, fractions, elapsed `[h]`, AM/PM, subseconds, the m/mm month-vs-minute rule, built-in ids 0-49, General's 11-character rule and `####` overflow; TEXT() uses the same engine; `parse_entry` implements Excel data entry (`50%`, `1/2/2020`, `12:30`, `1 1/2`, `$5`, `(5)` = -5, 15-digit truncation).
Recalculation: dirty propagation + lazy evaluation with an explicit work stack (1M-long chains must not overflow the stack); volatile functions (NOW TODAY RAND RANDBETWEEN OFFSET INDIRECT) re-evaluate every recalc and OFFSET/INDIRECT dependencies are discovered at eval time; circular reference yields 0 and a flag (or iterates per calcPr when enabled); XLSX load trusts cached values and does not recalc unless `fullCalcOnLoad` or a `<v>` is missing; manual calc mode respected.
XLSX read: resolve parts through [Content_Types].xml and relationships (never assume `sheet1.xml`), ZIP64, cell types n/s/str/b/e/inlineStr/d, shared strings with rich runs (skip phonetic runs, decode `_xHHHH_`, honour `xml:space`), shared (`t="shared"`) and array formulas (`t="array"` `ref`, exposed via `TableSource::array_formula`; dynamic arrays recognised through `cm` and `xl/metadata.xml` `XLDAPR`, and written back the same way with `_xlfn.` prefixes restored), `_xlfn.` prefixes stripped, date detection by parsing the format code (never by id alone), date1904, calcPr, defined names. Cell comments (legacy part + VML, and threaded comments with the persons part) and conditional formats (+ their `dxf` styles) are carried over by `kept_parts`/`WriteBook::keep`; for a sheet whose rows or columns were inserted or deleted they are moved through `KeptParts::remap_sheet` (vg-doc's `keep_remap` supplies the row/column map and rewrites rule formulas with vg-formula); Excel tables are read into `ListObject`s and written back. Cell formats (`CellXf`: font, fill, borders, alignment, number format id), merged ranges (`<mergeCells>`) and column/row default styles are read into the style sheet and `TableSource::merges/col_styles/row_styles` and written back by `SheetFeed`. In vg-doc the user's formats live in `Overlay::style` (`StyleLayer`: per-cell entries, one entry per whole column or row, the merge list; copy-on-write, ids interned into the shared style sheet), changed only by undoable `Command::Style` steps (`format.rs`). Charts (classic DrawingML charts in two- or one-cell anchors) are read eagerly at open (`XlsxBook::sheet_charts`), kept as their parts' bytes and written back through `KeptSheet::charts`, with only moved anchors and `<c:f>` formulas rewritten; the document moves them on row/column edits through `vg_core::Chart::moved`. Other drawings, pivots, VBA, images and the like are reported via `dropped_on_save` and dropped (re-emission is a later package).
XLSX write: streaming, schema element order validated against the ECMA XSDs in CI, sharedStrings, minimal deduplicated styles, `_xlfn.` prefixes restored, no calcChain, `fullCalcOnLoad=1`, strings over 32,767 chars truncated with a warning, sheet-name rules, shortest round-trip number text.
Dynamic arrays (spill, `#SPILL!`, `SEQUENCE`/`FILTER`/`SORT`/`UNIQUE`/...) and `LET`/`LAMBDA` (with `MAP`/`REDUCE`/`SCAN`/`BYROW`/`BYCOL`/`MAKEARRAY`) are implemented, and so are workbook defined names and structured references to Excel tables (`Sales[Amount]`, `[@Qty]`, `Sales[[#Totals],[Qty]]`: tables are read from and written back to XLSX table parts, handed to the engine like defined names, and follow inserted/deleted rows and columns). 3D references (`SUM(Sheet1:Sheet3!A1:B5)`, `'Jan 2024:Mar 2024'!B2`, also as defined names) cover the same range on every sheet between the endpoints in tab order (either way round; a missing endpoint is #REF!); SUM AVERAGE AVERAGEA COUNT COUNTA MAX MAXA MIN MINA PRODUCT STDEV(.S/.P/A/P/PA) VAR(.S/.P/A/P/PA) take them, any other function or operator gives #VALUE! (unverified); a row/column insert or delete on one covered sheet leaves them unchanged (their readers recalculate) unless the span is that sheet alone. vastgrid has no sheet insert/delete/move/rename yet; when it does, 3D references must follow Microsoft's rules: a sheet added (inserted, copied or moved) between the endpoints is included and one moved out of the span is excluded; deleting an endpoint sheet shrinks the span to the remaining sheets (#REF! only when every sheet of the span is gone); moving an endpoint changes the span to the sheets between the new positions; renaming an endpoint rewrites its name in every formula and defined name. `vg_formula`'s span resolution (`sheet_span_of`) relies on `SheetId` order being tab order, so a sheet move must keep that true or replace the lookup. External workbook references (`[1]Sheet1!A1`, `[1]!Name`) are a dedicated `Expr::External` node: they evaluate from the cached `<sheetDataSet>` of `xl/externalLinks/externalLinkN.xml` (read by vg-xlsx into `vg_core::ExternalBook`, handed to the engine like names and tables), show the linked file name in the formula bar (`'C:\data\[Book2.xlsx]Sheet1'!A1`), are stored as `[n]` and written back with the link parts and relationships byte for byte; structural edits leave them alone, copy/fill shifts their relative parts. The linked file is never opened implicitly. Data > Edit Links lists the links (found / not found, relative targets resolved against the workbook's directory), updates a link's cached values from the linked CSV/XLSX through the ordinary loaders (read-only, memory-capped, only on request, never on open), re-points a link, or breaks it (formulas become values, one undo step); a changed link is re-serialised on save, the others stay byte-identical. Deferred and documented (keep the cached value and the formula text for round-trip): locale-specific separators.
Quality gate: golden corpus of at least 2,000 formula cases (`testdata/formula/*.toml`), proptest parse/print round-trip and coercion tables, cargo-fuzz on parser/evaluator/numfmt/xlsx/csv, LibreOffice differential job with a known-divergence list, Excel-authored fixtures in `testdata/excel/` (the maintainer must contribute some).

## 8. GUI stack

egui + eframe 0.31 line (pin the latest 0.3x at WP6 time; bumping requires an API-change PR to the root manifest), `default-features = false`, features `glow`, `default_fonts`, `x11`, `wayland`. Reasons: smallest dependency tree and compile time among serious Rust GUI options (low-RAM box), immediate-mode painter suits a hand-painted virtual grid (about 50 rows x 25 cols drawn per frame, no widget tree), glow avoids the wgpu/naga tree, one static binary, no webview. `rfd` 0.15 with the xdg-portal feature (no GTK; WP6 verifies the required async feature compiles on Linux CI), `arboard` for the system clipboard (TSV and HTML flavours), system CJK/emoji fallback fonts (`vg-app/src/fonts.rs`, loaded on a background thread; colour emoji from a system CBDT/sbix font painted as bitmaps by `vg-app/src/emoji.rs`, monochrome elsewhere). Rejected: Slint (licensing), iced (bigger tree, weaker text-heavy grid), Tauri/Electron (webview banned), raw wgpu+glyphon (too much custom text/IME work).
Known gaps (documented): weak complex-script/RTL shaping and IME (CJK and emoji draw through system fallback fonts, colour emoji only from a system bitmap font, no joined ZWJ/flag glyphs), no native macOS menu bar, partial accessibility. The GridModel boundary and the egui-free vg-grid keep a later renderer swap contained.

## 9. Work packages (6, parallel; each owns disjoint paths; see the work_packages list for full briefs)

| WP | Owns | Summary |
|----|------|---------|
| wp1-csv | vg-csv, vg-bench, testdata/csv | mmap CSV reader, parallel progressive indexer, writer, generator, benches, fuzz |
| wp2-xlsx | vg-xlsx, testdata/xlsx | XLSX streaming reader and schema-correct writer |
| wp3-numfmt | vg-datetime, vg-numfmt, core/src/coerce.rs, testdata/numfmt | date serials, number formats, entry parsing, coercion rules |
| wp4-formula | vg-formula, vg-fn, testdata/formula | parser, evaluator, dependency graph, ~150 functions, golden corpus |
| wp5-query-doc | vg-query, vg-doc, testdata/query | sort/filter/search/stats jobs; then the Document integration layer |
| wp6-grid-app | vg-grid, vg-app | virtualization math, ViewportService, selection, egui application |

After wave 1 merges (lead): end-to-end wiring checks with `vg-bench run`, conformance.yml, release.yml, dedupe the private shared-formula shifter in vg-xlsx, kittest screenshot tests, Windows/macOS packaging.

## 10. Risks

- Frozen-interface mistakes ripple to every branch. Mitigation: contract tests plus MemTable in the skeleton, a human review of vg-core before fan-out, API changes only through core-only PRs.
- Excel semantics without Excel: LibreOffice diverges; golden cases start `unverified` until an Excel-authored fixture confirms them (snap-to-zero threshold, shifted weekdays for serials below 61, DATEDIF "MD", unsorted binary search, word-sort collation).
- Estimated row counts while indexing: resync after a byte anchor can land mid-record on pathological quoting; rows are labelled `~` and fuzzed.
- mmap hazards: truncation by another process causes SIGBUS/access violation; warn on network/removable paths, offer a buffered fallback later; Windows cannot replace a mapped file (save pipeline drops the map first).
- SIMD portability: scalar fallback differential-tested on all three OSes; custom SIMD is a stretch behind memchr's SIMD baseline.
- XLSX memory for very wide million-row sheets: the workbook memory budget (`ReadOptions::memory_budget`, on by default at 2 GiB) truncates at a row boundary with a warning; there is no spill to disk; an XLSX save over 1,048,576 rows splits into worksheets (reopened, the parts are separate sheets).
- XLSX save drops pivots/VBA/images/shapes etc. in v1 (charts are kept): explicit warning dialog and save-as-copy default.
- egui/OpenGL: macOS GL deprecation, headless VMs lacking GL 3.3, text/IME limits; wgpu feature flag and software fallback are future options.
- Toolchain/dependency drift: stable Rust 1.100 is pinned by `rust-toolchain.toml` (channel stable; workspace `rust-version = 1.85`); crates whose APIs churn (egui, quick-xml, zip) are used behind thin local adapters; Cargo.lock is committed; the stub manifest prints "unused workspace dependency" notes from cargo until crates start using their pins (harmless).
- Agent drift and Cargo.lock conflicts: path ownership CI job, AGENTS.md, take-main-and-recheck rule for Cargo.lock.
- Sort of 100M rows writes up to about 400 MB permutation plus runs to temp: configurable temp dir, progress and cancel.
- Licensing/trademark: MIT OR Apache-2.0, cargo-deny to block GPL dependencies, clean-room behaviour from public docs and observation, "Excel-compatible" wording only.
