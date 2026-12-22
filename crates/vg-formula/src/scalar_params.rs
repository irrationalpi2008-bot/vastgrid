//! Which parameters of vg-fn functions take a single value and are lifted over arrays.
//!
//! Bit i set = argument i is lifted by the function (mirrors the masks vg-fn functions pass to
//! `vg_fn::util::lift`). In a scalar (legacy, non-spilling) context a multi-cell reference passed
//! there is implicitly intersected with the formula's cell. Functions not listed have no such
//! parameter (aggregates, lookups, reference functions such as ISREF). Checked against vg-fn by
//! the `scalar_params_match_vg_fn` unit test in `eval.rs`.
//!
//! One table per vg-fn family so families can be extended independently: add a new function to
//! the table of the file that registers it.

/// Functions whose every parameter is lifted, per vg-fn family.
const ALL_SCALAR: &[&[&str]] = &[
    MATH,
    STAT,
    TEXT,
    INFO,
    LOGICAL,
    DATETIME,
    FINANCE,
    ENGINEERING,
];

/// math.rs
const MATH: &[&str] = &[
    "ABS",
    "ACOS",
    "ACOSH",
    "ACOT",
    "ACOTH",
    "ARABIC",
    "ASIN",
    "ASINH",
    "ATAN",
    "ATAN2",
    "ATANH",
    "BASE",
    "CEILING",
    "CEILING.MATH",
    "CEILING.PRECISE",
    "COMBIN",
    "COMBINA",
    "COS",
    "COSH",
    "COT",
    "COTH",
    "CSC",
    "CSCH",
    "DECIMAL",
    "DEGREES",
    "EVEN",
    "EXP",
    "FACT",
    "FACTDOUBLE",
    "FLOOR",
    "FLOOR.MATH",
    "FLOOR.PRECISE",
    "INT",
    "ISO.CEILING",
    "LN",
    "LOG",
    "LOG10",
    "MOD",
    "MROUND",
    "ODD",
    "PERMUT",
    "PERMUTATIONA",
    "POWER",
    "QUOTIENT",
    "RADIANS",
    "RANDBETWEEN",
    "ROMAN",
    "ROUND",
    "ROUNDDOWN",
    "ROUNDUP",
    "SEC",
    "SECH",
    "SIGN",
    "SIN",
    "SINH",
    "SQRT",
    "SQRTPI",
    "TAN",
    "TANH",
    "TRUNC",
];

/// stat.rs (and statdist.rs)
const STAT: &[&str] = &[];

/// text.rs
const TEXT: &[&str] = &[
    "CHAR",
    "CLEAN",
    "CODE",
    "DOLLAR",
    "EXACT",
    "FIND",
    "FIXED",
    "LEFT",
    "LEN",
    "LOWER",
    "MID",
    "NUMBERVALUE",
    "PROPER",
    "REPLACE",
    "REPT",
    "RIGHT",
    "SEARCH",
    "SUBSTITUTE",
    "TEXT",
    "TRIM",
    "UNICHAR",
    "UNICODE",
    "UPPER",
    "VALUE",
];

/// info.rs
const INFO: &[&str] = &[
    "ERROR.TYPE",
    "ISBLANK",
    "ISERR",
    "ISERROR",
    "ISEVEN",
    "ISLOGICAL",
    "ISNA",
    "ISNONTEXT",
    "ISNUMBER",
    "ISODD",
    "ISTEXT",
];

/// logical.rs
const LOGICAL: &[&str] = &["NOT"];

/// datetime.rs
const DATETIME: &[&str] = &[
    "DATE",
    "DATEDIF",
    "DATEVALUE",
    "DAY",
    "DAYS",
    "DAYS360",
    "EDATE",
    "EOMONTH",
    "HOUR",
    "ISOWEEKNUM",
    "MINUTE",
    "MONTH",
    "SECOND",
    "TIME",
    "TIMEVALUE",
    "WEEKDAY",
    "WEEKNUM",
    "YEAR",
    "YEARFRAC",
];

/// finance.rs
const FINANCE: &[&str] = &[];

/// engineering.rs
const ENGINEERING: &[&str] = &[
    "BESSELI",
    "BESSELJ",
    "BESSELK",
    "BESSELY",
    "BIN2DEC",
    "BIN2HEX",
    "BIN2OCT",
    "BITAND",
    "BITLSHIFT",
    "BITOR",
    "BITRSHIFT",
    "BITXOR",
    "CONVERT",
    "DEC2BIN",
    "DEC2HEX",
    "DEC2OCT",
    "DELTA",
    "GESTEP",
    "HEX2BIN",
    "HEX2DEC",
    "HEX2OCT",
    "OCT2BIN",
    "OCT2DEC",
    "OCT2HEX",
];

/// Functions where only some parameters are lifted: (name, mask).
const PARTIAL: &[(&str, u64)] = &[
    // datetime.rs
    ("NETWORKDAYS", 0b11),
    ("NETWORKDAYS.INTL", 0b11),
    ("WORKDAY", 0b11),
    ("WORKDAY.INTL", 0b11),
    // text.rs
    ("TEXTAFTER", 0b11101),
    ("TEXTBEFORE", 0b11101),
    // math.rs
    // stat.rs / statdist.rs
    // finance.rs
    // engineering.rs
    // database.rs
    // dynarray.rs
    // lookup.rs
];

/// Bit mask of the lifted parameters of `name` (0 when it has none).
pub(crate) fn scalar_params(name: &str) -> u64 {
    if ALL_SCALAR.iter().any(|t| t.contains(&name)) {
        return u64::MAX;
    }
    PARTIAL
        .iter()
        .find(|(n, _)| *n == name)
        .map_or(0, |(_, m)| *m)
}
