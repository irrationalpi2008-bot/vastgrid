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
Machine: Intel(R) Xeon(R) Processor @ 2.10GHz, 4 logical CPUs, 16.09 GB RAM, linux 6.18.44-fc-v4990 x86_64.

Cells: time of the measured operation · peak RSS of its process (warm page cache).

> **Development run, to be replaced.** Recorded on a 4-vCPU VM before the review fixes:
> memory figures in this block (RSS and RAM) are MiB/GiB although labelled MB/GB, and
> "after editing A1" excludes dirty propagation. The 5G column is missing on purpose.

| scenario | format | 100M | 1G |
|---|---|---|---|
| first-rows | csv | 2 ms · 55 MB | 2 ms · 56 MB |
| first-rows | xlsx | 5.7 s · 223 MB | 64.3 s · 1.99 GB |
| load | csv | 14 ms · 102 MB | 242 ms · 961 MB |
| load | xlsx | 6.7 s · 222 MB | 63.4 s · 1.99 GB |
| sort | csv | 86 ms · 139 MB | 1.7 s · 1.08 GB |
| sort | xlsx | 99 ms · 285 MB | 112 ms · 2.05 GB |
| filter | csv | 63 ms · 102 MB | 765 ms · 963 MB |
| filter | xlsx | 48 ms · 223 MB | 74 ms · 1.99 GB |
| stats | csv | 99 ms · 132 MB | 1.1 s · 986 MB |
| stats | xlsx | 104 ms · 252 MB | 122 ms · 2.02 GB |
| save | csv | 1.2 s · 103 MB | 11.7 s · 962 MB |
| save | xlsx | 16.4 s · 448 MB | 185 s · 3.97 GB |

| scenario | cells | full recalc | after editing A1 | setup (enter formulas) | peak RSS |
|---|---|---|---|---|---|
| recalc | 1000000 | 3.0 s | 0.11 ms | 2.5 s | 1.73 GB |
| recalc-chain | 1000000 | 2.6 s | 2.2 s | 2.3 s | 1.52 GB |

| file | rows x cols | on disk | CSV-equivalent | sheet XML | generated in |
|---|---|---|---|---|---|
| csv 100M | 1039964 x 12 | 100 MB | 100 MB | - | 226 ms |
| xlsx 100M | 1039964 x 12 | 94 MB | 100 MB | 445 MB | 7.2 s |
| csv 1G | 10192262 x 12 | 1.00 GB | 1000 MB | - | 2.2 s |
| xlsx 1G | 1048575 x 120 | 952 MB | 1.01 GB | 4.40 GB | 90.2 s |

<!-- vg-bench report: END -->

Notes on the development block: XLSX first-rows currently equals the full load because vg-doc
waits for the whole sheet inside `Document::open` (see "Known issues"; `vg_xlsx::open_workbook`
alone returned its first 256 rows after ~0.8 s on the 100 MB file). 5G as XLSX is reported
`skipped` on machines with less than ~17 GB available (1,048,575 rows x 596 cols = 625M cells,
~10 GB reader store at ~16 B/cell, over the 60% budget).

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

**Estimated runtime of the full suite** (`--sizes 100M,1G,5G`, this machine class): about
30 minutes on the first run (the 100M+1G part took 13.6 min here, dominated by XLSX 1G: generation
90 s, ~65 s load in each of its 6 child processes, save 185 s; CSV 5G adds ~2-3 min; 5G XLSX is
skipped on a 15 GB machine), about 1.5 min less when files are reused. Disk: ~6.1 GB of data
files plus up to 5 GB of transient save output (removed after each save, and stale save output
of killed runs is removed at suite start).

## Machine

The machine statement is the first line of the results block (from the result file's `machine`
object: CPU model, logical CPUs, RAM, OS, kernel, arch). Builds use stable Rust `--release`
(fat LTO, codegen-units 1).

## Known issues found while building the suite

- `vg-doc` `RealBackend::open` calls `XlsxBook::dropped_on_save()`, which waits for every sheet
  to finish loading, so `Document::open` on an XLSX blocks for the full load and first-rows is
  no faster than load.
- XLSX save through vg-doc re-opens the saved file while the previous store is still referenced,
  doubling peak memory during save.
- The vg-formula engine uses roughly 1.5-1.7 KB of RAM per formula cell (1M simple formulas peak
  at ~1.5-1.7 GB).
