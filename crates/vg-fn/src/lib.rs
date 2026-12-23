//! Excel worksheet function library with exact Excel semantics. Owned by WP4. One file per family
//! so work can be forked later; each module exposes `register(&mut Registry)`. Transcendentals use
//! `libm` for bit-identical results across OSes. Do NOT register the special forms listed in
//! vg-core's Registry docs (IF, IFS, IFERROR, IFNA, CHOOSE, SWITCH): vg-formula evaluates those.
use vg_core::Registry;

pub mod util;

pub mod complex;
pub mod database;
pub mod datetime;
pub mod dynarray;
pub mod engineering;
pub mod finance;
pub mod fmt;
pub mod info;
pub mod logical;
pub mod lookup;
pub mod math;
pub mod regexfn;
pub mod stat;
pub mod statdist;
pub mod text;

#[cfg(test)]
pub(crate) mod testutil;

pub fn default_registry() -> Registry {
    let mut r = Registry::default();
    math::register(&mut r);
    stat::register(&mut r);
    text::register(&mut r);
    regexfn::register(&mut r);
    logical::register(&mut r);
    info::register(&mut r);
    datetime::register(&mut r);
    lookup::register(&mut r);
    dynarray::register(&mut r);
    finance::register(&mut r);
    engineering::register(&mut r);
    complex::register(&mut r);
    database::register(&mut r);
    statdist::register(&mut r);
    r
}

#[cfg(test)]
mod registry_tests {
    use vg_core::FnFlags;

    #[test]
    fn registry_is_consistent() {
        let r = super::default_registry();
        let names: Vec<&str> = r.iter().map(|s| s.name).collect();
        assert!(names.len() >= 150, "only {} functions", names.len());
        for special in ["IF", "IFS", "IFERROR", "IFNA", "CHOOSE", "SWITCH"] {
            assert!(r.get(special).is_none(), "{special} is a special form");
        }
        for s in r.iter() {
            assert_eq!(s.name, s.name.to_ascii_uppercase());
            assert!(s.min_args <= s.max_args, "{}", s.name);
            if let Some(f) = s.file_name {
                assert!(f.ends_with(s.name), "{}", s.name);
            }
        }
        for v in ["NOW", "TODAY", "RAND", "RANDBETWEEN", "OFFSET", "INDIRECT"] {
            assert!(
                r.get(v)
                    .is_some_and(|s| s.flags.contains(FnFlags::VOLATILE)),
                "{v}"
            );
        }
        let mut sorted = names.clone();
        sorted.sort_unstable();
        eprintln!("{} functions: {}", sorted.len(), sorted.join(" "));
    }
}
