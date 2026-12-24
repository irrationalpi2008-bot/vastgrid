# Contributing to vastgrid

Thanks for helping. Bug reports, Excel-behaviour test cases, documentation and code are all
welcome. By contributing you agree that your work is licensed under MIT OR Apache-2.0 (see the
README's License section).

## Reporting bugs

Use the [bug report form](https://github.com/irrationalpi2008-bot/vastgrid/issues/new/choose).
The most useful reports include the vastgrid version (`vastgrid --version`), the OS, and a small
file that reproduces the problem. For a wrong formula result, include the formula, the inputs and
the value Excel shows.

## Building

```sh
git clone https://github.com/irrationalpi2008-bot/vastgrid && cd vastgrid
cargo run -p vg-app -- --demo          # debug build of the app with a generated table
cargo run --release -p vg-app -- FILE  # release build
```

Linux needs `libxkbcommon-dev libwayland-dev libx11-dev libgl1-mesa-dev`.

The root `cargo check` / `cargo test` skip `vg-app` (it is not a default member) so the engine
loop stays fast; pass `-p vg-app` or `--workspace` to include it.

## Before you open a pull request

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --exclude vg-app
cargo test -p vg-app                   # needs a display: xvfb-run -a cargo test -p vg-app on headless Linux
```

CI runs exactly these on Linux, Windows and macOS (`.github/workflows/ci.yml`); the `ci-ok` check
must be green before a merge. Pull requests that touch `packaging/` or the release workflow also
run a full packaging dry run.

### Rust version

`rust-toolchain.toml` pins the exact Rust release for local builds and every workflow, so a new
release cannot turn unrelated pull requests red with new lints. (Only the fuzz job differs: it needs
nightly.) To bump it, open a pull request that does only that:

1. Change `channel` in `rust-toolchain.toml` to the new release, for example `1.102.0`.
2. Run the commands above and fix what the new compiler, clippy and rustfmt report.
3. Update the version named in `ARCHITECTURE.md`.

## Ground rules

These are the project rules every contributor (human or agent) follows; [AGENTS.md](AGENTS.md)
has the full list used by the work-package agents.

- **Excel's behaviour is the specification.** LibreOffice is only a cheap cross-check. When you
  are not sure what Excel does, add the case to `testdata/` marked `unverified` instead of guessing.
- **Tests are required.** Unit tests for every change; golden files or proptests where a crate
  already uses them; benchmarks use criterion in `benches/` and do not run in `cargo test`.
- **`vg-core` is the frozen contract.** Changing a public type or trait there needs its own pull
  request touching only `vg-core`; open an issue titled `API change: ...` with the exact diff first.
  Do not change other crates' public signatures in passing.
- **Dependencies** are pinned once in the root `[workspace.dependencies]`; crates opt in with
  `name.workspace = true`. Adding a new external crate needs a short justification (binary size and
  build time matter: no tokio, serde, chrono or regex in core paths).
- **Code style:** rustfmt defaults, clippy clean with `-D warnings`, no `unwrap()` on user-data
  paths, no `unsafe` outside SIMD/mmap code and then with a `// SAFETY:` comment. Public items are
  documented.
- **The UI thread never blocks:** no disk I/O and no waiting on jobs in `vg-app`; long work is a
  cancellable job with progress.

## Where things live

See [ARCHITECTURE.md](ARCHITECTURE.md) for the crate graph and design. In short: file formats in
`vg-csv` / `vg-xlsx`, Excel semantics in `vg-datetime` / `vg-numfmt` / `vg-formula` / `vg-fn`,
data jobs in `vg-query`, the document model in `vg-doc`, the grid in `vg-grid` / `vg-app`.

## Releases

Maintainers: see [docs/releasing.md](docs/releasing.md).
