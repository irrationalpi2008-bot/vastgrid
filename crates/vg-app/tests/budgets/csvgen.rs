//! Fast, seeded generation of a large realistic CSV: one block of rows is formatted once and
//! written repeatedly, so even an opt-level 0 test build writes 1 GB in a few seconds.
use std::io::{BufWriter, Write};
use std::path::Path;

/// Header of the generated file (12 columns).
pub const HEADER: &str =
    "id,date,customer,city,amount,qty,ratio,active,code,category,note,updated\n";
pub const COLS: u32 = 12;

/// What was written.
#[derive(Clone, Copy, Debug)]
pub struct Generated {
    /// Data rows (header excluded).
    pub rows: u64,
    pub bytes: u64,
    pub block_rows: u64,
    pub blocks: u64,
}

/// xorshift64*: tiny, seeded, identical on every platform.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.max(1))
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in `0..n` (n > 0).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
}

const NAMES: &[&str] = &[
    "Alice Martin",
    "Bob Okafor",
    "Chen Wei",
    "Dana Kowalski",
    "Émile Durand",
    "Farah Haddad",
    "Gustavo Silva",
    "Hiro Tanaka",
    "Ingrid Larsen",
    "José Álvarez",
];
const CITIES: &[&str] = &[
    "\"Paris, FR\"",
    "Berlin",
    "\"Portland, OR\"",
    "Lagos",
    "\"São Paulo, BR\"",
    "Osaka",
    "Toronto",
    "\"Austin, TX\"",
];
const CATEGORIES: &[&str] = &["hardware", "software", "services", "support", "training"];
const NOTES: &[&str] = &[
    "",
    "ok",
    "\"He said \"\"ship it\"\", then left\"",
    "\"multi, comma, note\"",
    "follow up next week",
    "=not a formula",
    "\"line one, line two\"",
];

/// Appends one data row (1-based `id`) to `out`.
fn push_row(out: &mut String, rng: &mut Rng, id: u64) {
    use std::fmt::Write as _;
    let blank = |rng: &mut Rng| rng.below(23) == 0;
    let _ = write!(out, "{id},");
    if !blank(rng) {
        let _ = write!(
            out,
            "2024-{:02}-{:02}",
            1 + rng.below(12),
            1 + rng.below(28)
        );
    }
    out.push(',');
    out.push_str(NAMES[rng.below(NAMES.len() as u64) as usize]);
    out.push(',');
    if !blank(rng) {
        out.push_str(CITIES[rng.below(CITIES.len() as u64) as usize]);
    }
    let cents = rng.below(2_000_000) as i64 - 400_000;
    let _ = write!(out, ",{}.{:02},", cents / 100, (cents % 100).abs());
    if !blank(rng) {
        let _ = write!(out, "{}", rng.below(500));
    }
    let _ = write!(out, ",{:.4},", rng.unit());
    out.push_str(if rng.below(2) == 0 { "TRUE" } else { "FALSE" });
    // Leading zeros must survive (lossless open).
    let _ = write!(out, ",{:06},", rng.below(1_000_000));
    out.push_str(CATEGORIES[rng.below(CATEGORIES.len() as u64) as usize]);
    out.push(',');
    out.push_str(NOTES[rng.below(NOTES.len() as u64) as usize]);
    out.push(',');
    if !blank(rng) {
        let _ = write!(
            out,
            "2024-{:02}-{:02} {:02}:{:02}:{:02}",
            1 + rng.below(12),
            1 + rng.below(28),
            rng.below(24),
            rng.below(60),
            rng.below(60)
        );
    }
    out.push('\n');
}

/// Writes a seeded CSV of about `target_bytes` (at least one block) to `path`.
pub fn generate(path: &Path, target_bytes: u64, seed: u64) -> std::io::Result<Generated> {
    const BLOCK_BYTES: usize = 2 << 20;
    let mut rng = Rng::new(seed);
    let mut block = String::with_capacity(BLOCK_BYTES + 512);
    let mut block_rows = 0u64;
    while block.len() < BLOCK_BYTES {
        block_rows += 1;
        push_row(&mut block, &mut rng, block_rows);
    }
    let blocks = (target_bytes.saturating_sub(HEADER.len() as u64))
        .div_ceil(block.len() as u64)
        .max(1);
    let f = std::fs::File::create(path)?;
    let mut w = BufWriter::with_capacity(8 << 20, f);
    w.write_all(HEADER.as_bytes())?;
    for _ in 0..blocks {
        w.write_all(block.as_bytes())?;
    }
    w.flush()?;
    // Close the handle now (Windows maps the file next).
    drop(w.into_inner().map_err(|e| e.into_error())?);
    Ok(Generated {
        rows: block_rows * blocks,
        bytes: HEADER.len() as u64 + block.len() as u64 * blocks,
        block_rows,
        blocks,
    })
}
