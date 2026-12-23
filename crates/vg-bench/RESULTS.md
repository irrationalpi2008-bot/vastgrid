# vastgrid end-to-end benchmark results

Produced by `vg-bench suite` (`src/suite.rs`, `src/scenario.rs`) and rendered with
`vg-bench report` (`src/report.rs`).

## How to reproduce

```sh
cargo build --release -p vg-bench
# Full suite (generates ~6 GB of CSV + ~1 GB of XLSX into DIR on the first run, reuses them later):
./target/release/vg-bench suite --sizes 100M,1G,5G --dir /path/to/benchdata \
    --out results.json --md results.md --timeout 1800
# Only print what would be generated / skipped:
./target/release/vg-bench suite --sizes 100M,1G,5G --dir /path/to/benchdata --plan-only
# Render a result file, or compare against an earlier run (adds (+x%) deltas to every number):
./target/release/vg-bench report results.json
./target/release/vg-bench report after.json --base before.json
```

Options: `--formats csv,xlsx`, `--scenarios first-rows,load,...`, `--recalc-cells N` (default
1,000,000), `--mem-budget-mb MB` (XLSX feasibility check, decimal MB, default 60% of
`MemAvailable`), `--clean` (delete each data file after its scenarios), `--cold` (drop the page
cache before every file scenario; Linux, root; the suite aborts if the first drop fails),
`--seed S`, `--timeout SECS` (finite, > 0, clamped to 7 days).

## Results

To update: replace everything between the two markers with the output of
`vg-bench report results.json` (it starts with the machine statement, then the main table).
The first table is the one the README quotes.

<!-- vg-bench report: BEGIN -->
Machine: Intel(R) Xeon(R) Processor @ 2.10GHz, 4 logical CPUs, 16.87 GB RAM, linux 6.18.44-fc-v4990 x86_64.

Cells: time of the measured operation · peak RSS of its process (decimal MB/GB; warm page cache).

| scenario | format | 100M | 1G | 5G |
|---|---|---|---|---|
| first-rows | csv | 2 ms · 58 MB | 4 ms · 59 MB | 8 ms · 59 MB |
| first-rows | xlsx | 809 ms · 133 MB | 50 ms · 13 MB | skipped[^1] |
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

| scenario | cells | full recalc | after editing A1 | setup (enter formulas) | peak RSS |
|---|---|---|---|---|---|
| recalc | 1000000 | 2.6 s | 0.19 ms | 2.0 s | 1.95 GB |
| recalc-chain | 1000000 | 2.3 s | 2.3 s | 1.6 s | 1.73 GB |

| file | rows x cols | on disk | CSV-equivalent | sheet XML | generated in |
|---|---|---|---|---|---|
| csv 100M | 1039964 x 12 | 100 MB | 100 MB | - | reused |
| xlsx 100M | 1039964 x 12 | 94 MB | 100 MB | 445 MB | reused |
| csv 1G | 10192262 x 12 | 1.00 GB | 1000 MB | - | reused |
| xlsx 1G | 1048575 x 120 | 952 MB | 1.01 GB | 4.40 GB | reused |
| csv 5G | 50075029 x 12 | 5.00 GB | 5.00 GB | - | reused |

[^1]: 5G as XLSX = 1048575 rows x 596 cols = 625M cells (the row limit forces width); the reader keeps every cell in RAM (~16 B/cell => ~10.0 GB) which exceeds the memory budget of 9.8 GB

[^3]: Re-measured on 2026-12-23 after the XLSX load/save speed-up (threaded inflate, in-buffer fast path for plain cells, parallel-block DEFLATE with a zlib-rs backend). Before, on the same machine and data: load 4.5 s / 52.6 s, save 8.2 s / 97.7 s (100M / 1G; peak RSS 234 MB / 2.09 GB and 342 MB / 2.52 GB). Run-to-run spread at 100M is about +-15%. All other rows are not re-measured and keep their earlier values.

<!-- vg-bench report: END -->

Run on 2026-12-22 on a quiet cloud VM (Intel Xeon @ 2.10 GHz, 4 vCPUs, 16.9 GB RAM, Linux
6.18 x86_64, stable Rust, release build with fat LTO), warm page cache, against `main` at
d59e7c6 (vg-formula with dynamic arrays; vg-doc with lazy `dropped_on_save`, structure edits and
spills). No sanity warnings were raised. Data files were reused from an identical run on e419a77
an hour earlier. Compared with that run, XLSX first rows dropped from 5.0 s to 0.81 s (100M) and
from 49 s to 9.7 s (1G) because vg-doc no longer waits for the whole workbook, and XLSX save got
about 27% faster. CSV save was about 35-43% slower on d59e7c6; vg-doc's save feed was fixed in #25 (see the re-measured row). The `save | csv` row was re-measured on main at 046a1f2 (after the vg-doc save-feed fix in #25): 658 ms / 6.7 s / 32.3 s, previously 1.4 s / 13.6 s / 64.3 s on d59e7c6.

Reading the table:
- CSV peak RSS includes the resident pages of the memory-mapped file, so it grows to roughly the
  file size for scenarios that touch every row; those pages are reclaimable cache, not heap
  (heap-only figures are `rss_anon_mb` in the JSON).
- XLSX first-rows used to be dominated by `xl/sharedStrings.xml`, which vg-xlsx parsed completely
  before the first sheet rows: 36 MB in the 100M file (0.81 s) and 323 MB in the 1G file (9.7 s;
  12.0-12.4 s when re-measured on the same machine later). vg-xlsx now parses parts over 4 MB on
  a background thread and a sheet waits only for the strings it uses: the 1G file shows its
  first rows in 18-50 ms (two runs; 1G only, 100M not re-measured), and its full load stayed at
  71-75 s (noise-level difference before/after).
- XLSX sort/filter/stats are about as fast at "1G" as at "100M": both tables have about 1M rows
  and the operation touches a single column; "1G" XLSX is wider (120 columns), not longer.
- 5G as XLSX is `skipped`: the 1,048,576-row limit forces 596 columns, which is 625M cells or
  about 10 GB of reader store. That is above this suite's feasibility limit (60% of available
  RAM). The limit is not vg-xlsx's `ReadOptions::memory_budget`.
- Save time ends when the saved file has been renamed into place and re-opened by vg-doc. It
  does not include an fsync.

## Methodology

**Sizes.** A size of N bytes means a table whose CSV text is N bytes ("CSV-equivalent payload"),
so CSV and XLSX rows of the table hold the same amount of data. CSV files have 12 columns of the
numeric profile (row id, integers, two-decimal numbers, words, ISO dates, negative decimals) and
as many rows as fit (10.2M rows per GB). An XLSX sheet stops at 1,048,576 rows, so above that the
table keeps 1,048,575 data rows (+ header) and gets wider; its on-disk size (deflate) and the
uncompressed sheet XML are reported separately. Sizes that cannot be loaded within the memory
budget are reported as `skipped` with the reason instead of being faked.

**Generation.** `vg-bench gen` / `gen-xlsx` are seeded (xorshift) and constant-memory: CSV is
streamed through a 1 MB buffer, XLSX through vg-xlsx's streaming writer. Files are named after
everything that determines their content and are reused across runs (CSV is written to `.part`
and renamed, XLSX via the writer's temp file + rename, so a crash never leaves a reusable
partial file).

**Isolation.** Every scenario runs in a fresh child process (`vg-bench scenario`, re-invoking the
current executable), so its peak RSS is its own. File scenarios go through `vg_doc::Document`,
the layer the app uses, and are polled the way the UI polls (`Document::poll` on wake-ups).

| scenario | what is timed |
|---|---|
| first-rows | `Document::open` until a 50 x 30 window fetched through the `GridModel` has text (first paint) |
| load | `Document::open` until the source reports `rows_exact` (CSV fully indexed / XLSX fully loaded) |
| sort | after load: `Document::sort` ascending on `c3` (two-decimal numbers) over all rows until `JobDone`; checks the first screen is ascending |
| filter | after load: `Document::filter(c2 > 50000)` (~50% of rows) until `JobDone` |
| stats | after load: `Document::column_stats(c3)` until `JobDone` |
| save | after load: edit one cell (so the unchanged-file copy fast path is not taken), then `Document::save` of the whole sheet in the source's format to a new file until `JobDone`. Includes vg-doc's re-open of the saved file (cheap for CSV; for XLSX it is a second full load while the old store is still alive, which is why XLSX save peaks at ~2x the load RSS). No `fsync`: the time ends when the writer has renamed its temp file and vg-doc has re-opened it, so dirty pages may still be in the OS cache (measures the app's save latency, not durability) |
| recalc | vg-formula `Engine` with `vg_fn::default_registry()`: 1M independent formulas `=A{n}*2+B{n}` over an in-memory provider; timed = full `recalc` from dirty; also reports formula entry time and the edit: A1 gets a new value, timed from `mark_changed(A1)` (dirty propagation, also reported alone as `edit_propagate_s`) until all dependents are recomputed |
| recalc-chain | as recalc with a 1M-long dependency chain `D{n}=D{n-1}+A{n}`; editing A1 recomputes the whole chain |

Every file scenario except first-rows also records `first_rows_s` and `load_s` (the open that
preceded the operation) as secondary metrics in the JSON; first-rows records only `file_bytes`.
Sanity checks add a `WARNING` note (shown as a footnote in reports) when the sorted view's first
screen is not ascending, the filter keeps a fraction outside 40-60%, stats sees fewer numeric
cells than rows, or any of 16 checked formula cells has a wrong value.

**Cache.** Default is a warm page cache: the parent reads the data file once sequentially
before each file scenario. `--cold` drops the page cache instead (Linux, root). Cold numbers
mostly move first-rows/load for CSV; XLSX is CPU-bound (inflate + XML parse).

**Memory.** All memory figures are decimal (1 MB = 10^6 bytes, 1 GB = 10^9 bytes); the kernel's
`kB` (KiB) values are converted. Peak RSS is Linux `VmHWM` from `/proc/self/status`, read at the
end of the scenario (it is a high-water mark). It includes resident pages of memory-mapped
files, so CSV scenarios that touch the whole file show roughly the file size (pages the kernel
can drop at any time), not heap. `rss_anon_mb` in the JSON is heap + stacks sampled right after
the measured operation, while the document is still open. macOS/Windows report `n/a` (no FFI in
this crate). The JSON unit strings stay `MB`.

**Time bounds.** Each scenario has a deadline (`--timeout`, default 1800 s): the child cancels
its running job (`Document::cancel`, recalc `Cancel`) and reports `timeout`; the parent kills a
child that has not exited 30 s after its deadline. XLSX open inside vg-doc is not cancellable,
so that case relies on the kill.

**Runtime of the full suite** (`--sizes 100M,1G,5G`, the machine above): about 11 minutes on
the first run, dominated by XLSX 1G (75 s generation, about 50 s load in each of its 6 child
processes, 138 s save). 5G XLSX is skipped on a 17 GB machine. About 1.5 min less when files are
reused. Disk: ~6.1 GB of data
files plus up to 5 GB of transient save output (removed after each save, and stale save output
of killed runs is removed at suite start).

## Machine

The machine statement is the first line of the results block (from the result file's `machine`
object: CPU model, logical CPUs, RAM, OS, kernel, arch). Builds use stable Rust `--release`
(fat LTO, codegen-units 1).

## Known issues found while building the suite

- (Fixed in d59e7c6) `vg-doc` `RealBackend::open` used to call `XlsxBook::dropped_on_save()`
  eagerly, which made `Document::open` on an XLSX wait for the full load.
- XLSX save through vg-doc re-opens the saved file while the previous store is still referenced,
  doubling peak memory during save.
- The vg-formula engine uses roughly 1.5-1.7 KB of RAM per formula cell (1M simple formulas peak
  at ~1.5-1.7 GB).
