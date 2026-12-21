//! Dev-only: synthetic data generation, end-to-end benchmark scenarios, golden-corpus runners.
//! Owned by WP1. Nothing here is generated into git; CI generates files on the runner.
#![allow(unused_variables)]
use std::path::Path;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Mixed ints/floats/short text/dates.
    Numeric,
    /// Wide text columns.
    Wide,
    /// Quoted fields with embedded delimiters, quotes and newlines.
    Quoted,
    /// Ragged rows (missing/extra fields).
    Ragged,
}

/// Streams a seeded, deterministic CSV of `rows` x `cols` to `out` in constant memory.
pub fn generate(
    profile: Profile,
    rows: u64,
    cols: u32,
    seed: u64,
    out: &Path,
) -> std::io::Result<()> {
    todo!()
}
