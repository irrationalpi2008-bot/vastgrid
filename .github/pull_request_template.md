## What and why
<!-- What does this change, and why? Link the issue it fixes (Fixes #123). -->

## How it was tested
<!-- Commands you ran, files you opened, platforms you tried. Screenshots for UI changes. -->

## Checklist
- [ ] `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and the tests for the crates I touched pass
- [ ] New behaviour has tests (unit tests; golden cases in `testdata/` for Excel behaviour, marked `unverified` if not confirmed against Excel)
- [ ] No public type or trait in `vg-core` changed (otherwise: a separate `API change:` issue and PR, see CONTRIBUTING.md)
- [ ] User-visible change noted under `## [Unreleased]` in `CHANGELOG.md`
- [ ] Performance-sensitive paths (open, index, scroll fetch, sort/filter/search/stats): benchmark numbers attached
- [ ] Work-package branches (`wp/<id>`): only paths owned in `.github/wp-paths.txt` changed
