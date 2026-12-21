## Work package
<!-- wp1-csv | wp2-xlsx | wp3-numfmt | wp4-formula | wp5-query-doc | wp6-grid-app -->

## What changed

## Checklist
- [ ] Only files owned by this work package changed (CI `ownership` job)
- [ ] `cargo fmt`, `cargo clippy -- -D warnings`, `cargo test -p <crate>` green
- [ ] No public signature in `vg-core` or another crate changed (otherwise: separate API-change PR)
- [ ] Perf: criterion/bench numbers attached for hot paths (open-to-first-row, index MB/s, fetch latency, sort/filter/stats)
- [ ] Compat: golden cases added for every Excel behaviour touched; unverified-against-Excel cases marked `unverified`
