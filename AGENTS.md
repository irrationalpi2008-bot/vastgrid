# Rules for coding agents working on vastgrid

1. You own exactly the paths listed for your work package in `.github/wp-paths.txt`. Edit nothing else.
   `Cargo.lock` is the only shared file; on a conflict take main's version and re-run `cargo check`.
2. Branch `wp/<id>` (for example `wp/wp1-csv`), one PR, CI must be green. Never push to `main`.
3. Do not change public signatures of other crates, and never edit the root `Cargo.toml`.
   If a frozen interface in `vg-core` is wrong, stop and open an issue titled `API change: ...`
   describing the exact diff; the lead lands it in a PR touching only `vg-core`, then you rebase.
4. External dependencies: add `name.workspace = true` to your own crate's `Cargo.toml` using the versions
   already pinned in the root `[workspace.dependencies]`. If you need one that is not there, open an API-change issue.
5. Everything is built and tested in CI. On the low-RAM dev box only run `cargo check -p <crate>` and
   `cargo test -p <crate>` (set `CARGO_BUILD_JOBS=2`). Never build the whole workspace in release locally.
6. Replace `todo!()` bodies and remove the `#![allow(unused_variables)]` in your crate once it is implemented.
   Public items you add beyond the stub API must be documented and tested.
7. Tests are mandatory: unit tests, plus proptest/golden files where the brief says so. Benchmarks use
   criterion in `benches/` and must not run in the default `cargo test`.
8. Excel behaviour is the spec. When unsure, write the case into `testdata/` marked `unverified` instead of guessing silently.
9. Use rustfmt defaults, no `unwrap()` on user data paths, no `unsafe` outside SIMD/mmap code with a `// SAFETY:` comment.
