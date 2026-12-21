//! Excel worksheet function library with exact Excel semantics. Owned by WP4. One file per family
//! so work can be forked later; each module exposes `register(&mut Registry)`. Transcendentals use
//! `libm` for bit-identical results across OSes. Do NOT register the special forms listed in
//! vg-core's Registry docs (IF, IFS, IFERROR, IFNA, CHOOSE, SWITCH): vg-formula evaluates those.
use vg_core::Registry;

pub mod util;

pub mod datetime;
pub mod fmt;
pub mod info;
pub mod logical;
pub mod lookup;
pub mod math;
pub mod stat;
pub mod text;

#[cfg(test)]
pub(crate) mod testutil;

pub fn default_registry() -> Registry {
    let mut r = Registry::default();
    math::register(&mut r);
    stat::register(&mut r);
    text::register(&mut r);
    logical::register(&mut r);
    info::register(&mut r);
    datetime::register(&mut r);
    lookup::register(&mut r);
    r
}
