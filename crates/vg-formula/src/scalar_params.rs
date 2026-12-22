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
    "ASIN",
    "ASINH",
    "ATAN",
    "ATAN2",
    "ATANH",
    "CEILING",
    "CEILING.MATH",
    "COMBIN",
    "COS",
    "COSH",
    "DEGREES",
    "EVEN",
    "EXP",
    "FACT",
    "FACTDOUBLE",
    "FLOOR",
    "FLOOR.MATH",
    "INT",
    "LN",
    "LOG",
    "LOG10",
    "MOD",
    "MROUND",
    "ODD",
    "PERMUT",
    "POWER",
    "QUOTIENT",
    "RADIANS",
    "RANDBETWEEN",
    "ROUND",
    "ROUNDDOWN",
    "ROUNDUP",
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
const STAT: &[&str] = &[
    "BETA.DIST",
    "BETA.INV",
    "BETADIST",
    "BETAINV",
    "BINOM.DIST",
    "BINOM.DIST.RANGE",
    "BINOM.INV",
    "BINOMDIST",
    "CHIDIST",
    "CHIINV",
    "CHISQ.DIST",
    "CHISQ.DIST.RT",
    "CHISQ.INV",
    "CHISQ.INV.RT",
    "CONFIDENCE",
    "CONFIDENCE.NORM",
    "CONFIDENCE.T",
    "CRITBINOM",
    "ERF",
    "ERF.PRECISE",
    "ERFC",
    "ERFC.PRECISE",
    "EXPON.DIST",
    "EXPONDIST",
    "F.DIST",
    "F.DIST.RT",
    "F.INV",
    "F.INV.RT",
    "FDIST",
    "FINV",
    "FISHER",
    "FISHERINV",
    "GAMMA",
    "GAMMA.DIST",
    "GAMMA.INV",
    "GAMMADIST",
    "GAMMAINV",
    "GAMMALN",
    "GAMMALN.PRECISE",
    "GAUSS",
    "HYPGEOM.DIST",
    "HYPGEOMDIST",
    "LOGINV",
    "LOGNORM.DIST",
    "LOGNORM.INV",
    "LOGNORMDIST",
    "NEGBINOM.DIST",
    "NEGBINOMDIST",
    "NORM.DIST",
    "NORM.INV",
    "NORM.S.DIST",
    "NORM.S.INV",
    "NORMDIST",
    "NORMINV",
    "NORMSDIST",
    "NORMSINV",
    "PHI",
    "POISSON",
    "POISSON.DIST",
    "STANDARDIZE",
    "T.DIST",
    "T.DIST.2T",
    "T.DIST.RT",
    "T.INV",
    "T.INV.2T",
    "TDIST",
    "TINV",
    "WEIBULL",
    "WEIBULL.DIST",
];

/// text.rs
const TEXT: &[&str] = &[
    "ASC",
    "CHAR",
    "CLEAN",
    "CODE",
    "DBCS",
    "DOLLAR",
    "EXACT",
    "FIND",
    "FINDB",
    "FIXED",
    "LEFT",
    "LEFTB",
    "LEN",
    "LENB",
    "LOWER",
    "MID",
    "MIDB",
    "NUMBERVALUE",
    "PROPER",
    "REPLACE",
    "REPLACEB",
    "REPT",
    "RIGHT",
    "RIGHTB",
    "SEARCH",
    "SEARCHB",
    "SUBSTITUTE",
    "TEXT",
    "TRIM",
    "UNICHAR",
    "UNICODE",
    "UPPER",
    "VALUE",
    "VALUETOTEXT",
];

/// info.rs
const INFO: &[&str] = &[
    "ERROR.TYPE",
    "INFO",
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
const FINANCE: &[&str] = &[
    "ACCRINT",
    "COUPDAYBS",
    "COUPDAYS",
    "COUPDAYSNC",
    "COUPNCD",
    "COUPNUM",
    "COUPPCD",
    "CUMIPMT",
    "CUMPRINC",
    "DB",
    "DDB",
    "DISC",
    "DOLLARDE",
    "DOLLARFR",
    "DURATION",
    "EFFECT",
    "FV",
    "INTRATE",
    "IPMT",
    "ISPMT",
    "MDURATION",
    "NOMINAL",
    "NPER",
    "PDURATION",
    "PMT",
    "PPMT",
    "PRICE",
    "PRICEDISC",
    "PRICEMAT",
    "PV",
    "RATE",
    "RECEIVED",
    "RRI",
    "SLN",
    "SYD",
    "TBILLEQ",
    "TBILLPRICE",
    "TBILLYIELD",
    "VDB",
    "YIELD",
    "YIELDDISC",
    "YIELDMAT",
];

/// engineering.rs
const ENGINEERING: &[&str] = &[];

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
    ("FORECAST", 0b1),
    ("FORECAST.LINEAR", 0b1),
    ("PERCENTRANK", 0b110),
    ("PERCENTRANK.EXC", 0b110),
    ("PERCENTRANK.INC", 0b110),
    ("PROB", 0b1100),
    ("T.TEST", 0b1100),
    ("TRIMMEAN", 0b10),
    ("TTEST", 0b1100),
    // finance.rs
    ("FVSCHEDULE", 0b1),
    ("IRR", 0b10),
    ("MIRR", 0b110),
    ("NPV", 0b1),
    ("XIRR", 0b100),
    ("XNPV", 0b1),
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
