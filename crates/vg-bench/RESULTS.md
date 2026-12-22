# vastgrid end-to-end benchmark results

Produced by `vg-bench suite` (see `src/suite.rs`, `src/scenario.rs`) and rendered with
`vg-bench report`. Numbers marked **TBD (lead)** are filled in from the reference run on a quiet
machine; the 100 MB and 1 GB columns below come from a development run (see "Machine").

## How to reproduce

```sh
cargo build --release -p vg-bench
# Full suite (generates ~6 GB CSV + ~1 GB XLSX into DIR on first run, reuses them afterwards):
./target/release/vg-bench suite --sizes 100M,1G,5G --dir /path/to/benchdata \
    --out results.json --md results.md --timeout 1800
# Only print what would be generated / skipped:
./target/release/vg-bench suite --sizes 100M,1G,5G --dir /path/to/benchdata --plan-only
# Render, or compare against an earlier run (adds (+x%) deltas to every number):
./target/release/vg-bench report results.json
./target/release/vg-bench report after.json --base before.json
```

Useful options: `--formats csv,xlsx`, `--scenarios load,sort,...`, `--recalc-cells N`
(default 1,000,000), `--mem-budget-mb MB` (XLSX feasibility check, default 60% of
`MemAvailable`), `--clean` (delete each data file after its scenarios), `--cold` (drop the page
cache before every file scenario; Linux, root only), `--seed S`.

## Results

Cells: time of the measured operation · peak RSS of the process that ran it (warm page cache).

| scenario | format | 100M | 1G | 5G |
|---|---|---|---|---|
| first-rows | csv | 2 ms · 55 MB | 2 ms · 56 MB | TBD (lead) |
| first-rows | xlsx | 5.7 s · 223 MB [^xfirst] | 64.3 s · 1.99 GB [^xfirst] | skipped [^x5g] |
| load | csv | 14 ms · 102 MB | 242 ms · 961 MB | TBD (lead) |
| load | xlsx | 6.7 s · 222 MB | 63.4 s · 1.99 GB | skipped [^x5g] |
| sort | csv | 86 ms · 139 MB | 1.7 s · 1.08 GB | TBD (lead) |
| sort | xlsx | 99 ms · 285 MB | 112 ms · 2.05 GB | skipped [^x5g] |
| filter | csv | 63 ms · 102 MB | 765 ms · 963 MB | TBD (lead) |
| filter | xlsx | 48 ms · 223 MB | 74 ms · 1.99 GB | skipped [^x5g] |
| stats | csv | 99 ms · 132 MB | 1.1 s · 986 MB | TBD (lead) |
| stats | xlsx | 104 ms · 252 MB | 122 ms · 2.02 GB | skipped [^x5g] |
| save | csv | 1.2 s · 103 MB | 11.7 s · 962 MB | TBD (lead) |
| save | xlsx | 16.4 s · 448 MB | 185 s · 3.97 GB | skipped [^x5g] |

Size-independent scenarios (vg-formula `Engine`, 1,000,000 formula cells):

| scenario | cells | full recalc | after editing A1 | setup (enter formulas) | peak RSS |
|---|---|---|---|---|---|
| recalc | 1000000 | 3.0 s | 0.11 ms | 2.5 s | 1.73 GB |
| recalc-chain | 1000000 | 2.6 s | 2.2 s | 2.3 s | 1.52 GB |

Generated files (seed 1, numeric profile):

| file | rows x cols | on disk | CSV-equivalent | sheet XML | generated in |
|---|---|---|---|---|---|
| csv 100M | 1039964 x 12 | 100 MB | 100 MB | - | 0.2 s |
| xlsx 100M | 1039964 x 12 | 94 MB | 100 MB | 445 MB | 7.2 s |
| csv 1G | 10192262 x 12 | 1.00 GB | 1.00 GB | - | 2.2 s |
| xlsx 1G | 1048575 x 120 | 952 MB | 1.01 GB | 4.40 GB | 90 s |
| csv 5G | 50075029 x 12 | TBD (lead) | 5.00 GB | - | TBD (lead) |
| xlsx 5G | skipped [^x5g] | | | | |

[^xfirst]: XLSX first-rows currently equals the full load: `vg_doc` waits for the whole sheet
    inside `Document::open` (see "Known issues"). `vg_xlsx::open_workbook` alone returns its first
    256 rows after ~0.8 s on the 100 MB file.
[^x5g]: 5G as XLSX = 1,048,575 rows x 596 cols = 625M cells (the row limit forces width); the
    reader keeps every cell in RAM (~16 B/cell => ~10 GB), which exceeds the memory budget
    (60% of available RAM) of the 15 GB reference machine. On a machine with >= ~24 GB free the
    suite runs it automatically.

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
| save | after load: edit one cell (so the unchanged-file copy fast path is not taken), then `Document::save` of the whole sheet in the source's format to a new file until `JobDone`. Includes vg-doc's re-open of the saved file (cheap for CSV; for XLSX it is a second full load while the old store is still alive, which is why XLSX save peaks at ~2x the load RSS) |
| recalc | vg-formula `Engine` with `vg_fn::default_registry()`: 1M independent formulas `=A{n}*2+B{n}` over an in-memory provider; timed = full `recalc` from dirty; also reports formula entry time and the incremental recalc after `mark_changed(A1)` |
| recalc-chain | as recalc with a 1M-long dependency chain `D{n}=D{n-1}+A{n}`; editing A1 recomputes the whole chain |

Load/first-rows time is recorded as a secondary metric for every file scenario in the JSON.

**Cache.** Default is a warm page cache: the parent reads the data file once sequentially
before each file scenario. `--cold` drops the page cache instead (Linux, root). Cold numbers
mostly move first-rows/load for CSV; XLSX is CPU-bound (inflate + XML parse).

**Peak RSS.** Linux `VmHWM` from `/proc/self/status` at the end of the scenario. It includes
resident pages of memory-mapped files, so CSV scenarios that touch the whole file show roughly
the file size (pages the kernel can drop at any time), not heap; `rss_anon_mb` (heap + stacks at
the end) is in the JSON. macOS/Windows report `n/a` (no FFI in this crate).

**Time bounds.** Each scenario has a deadline (`--timeout`, default 1800 s): the child cancels
its running job (`Document::cancel`, recalc `Cancel`) and reports `timeout`; the parent kills a
child that has not exited 30 s after its deadline. XLSX open inside vg-doc is not cancellable,
so that case relies on the kill.

**Estimated runtime of the full suite** (`--sizes 100M,1G,5G`, this machine class): about
30 minutes on the first run (the 100M+1G part took 13.6 min here, dominated by XLSX 1G: generation
90 s, ~65 s load in each of its 6 child processes, save 185 s; CSV 5G adds ~2-3 min; 5G XLSX is
skipped on a 15 GB machine), about 1.5 min less when files are reused. Disk: ~6.1 GB of data files plus up to 5 GB of
transient save output.

## Machine

Development run (100M/1G columns above):

- CPU: Intel Xeon Processor @ 2.30 GHz, 4 vCPUs (VM)
- RAM: 15 GB, no swap
- OS: Linux 6.18 x86_64
- Toolchain: stable Rust, `--release` (fat LTO, codegen-units 1)

Reference run: **TBD (lead)** (CPU, cores, RAM, disk, OS, commit).

## Known issues found while building the suite

- `vg-doc` `RealBackend::open` calls `XlsxBook::dropped_on_save()`, which waits for every sheet
  to finish loading, so `Document::open` on an XLSX blocks for the full load and first-rows is
  no faster than load.
- XLSX save through vg-doc re-opens the saved file while the previous store is still referenced,
  doubling peak memory during save.
- The vg-formula engine uses roughly 1.5-1.7 KB of RAM per formula cell (1M simple formulas peak
  at ~1.5-1.7 GB).
