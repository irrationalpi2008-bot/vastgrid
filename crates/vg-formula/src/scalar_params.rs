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
    "BAHTTEXT",
    "CHAR",
    "CLEAN",
    "CODE",
    "DBCS",
    "DOLLAR",
    "ENCODEURL",
    "EXACT",
    "FIND",
    "FINDB",
    "FIXED",
    "HYPERLINK",
    "LEFT",
    "LEFTB",
    "LEN",
    "LENB",
    "LOWER",
    "MID",
    "MIDB",
    "NUMBERVALUE",
    "PROPER",
    "REGEXREPLACE",
    "REGEXTEST",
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
    "ACCRINTM",
    "AMORLINC",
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
    "ODDFPRICE",
    "ODDFYIELD",
    "ODDLPRICE",
    "ODDLYIELD",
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
    "COMPLEX",
    "CONVERT",
    "DEC2BIN",
    "DEC2HEX",
    "DEC2OCT",
    "DELTA",
    "GESTEP",
    "HEX2BIN",
    "HEX2DEC",
    "HEX2OCT",
    "IMABS",
    "IMAGINARY",
    "IMARGUMENT",
    "IMCONJUGATE",
    "IMCOS",
    "IMCOSH",
    "IMCOT",
    "IMCSC",
    "IMCSCH",
    "IMDIV",
    "IMEXP",
    "IMLN",
    "IMLOG10",
    "IMLOG2",
    "IMPOWER",
    "IMREAL",
    "IMSEC",
    "IMSECH",
    "IMSIN",
    "IMSINH",
    "IMSQRT",
    "IMSUB",
    "IMTAN",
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

/// Functions that lift inline arrays in some argument positions (vg-fn's `lift_arrays` and
/// `with_k`) but read a multi-cell *reference* there as a range or intersect it: (name, mask).
/// In the array context of a spilling formula Excel lifts such a reference too, so the
/// evaluator passes it as an array. Checked against vg-fn by `array_params_match_vg_fn` in
/// `eval.rs`.
const ARRAY_PARAMS: &[(&str, u64)] = &[
    // lookup.rs: the lookup value (and the VLOOKUP/HLOOKUP index).
    ("VLOOKUP", 0b101),
    ("HLOOKUP", 0b101),
    ("LOOKUP", 0b1),
    ("MATCH", 0b1),
    ("XLOOKUP", 0b1),
    ("XMATCH", 0b1),
    // stat.rs / math.rs: *IF(S) criteria.
    ("COUNTIF", 0b10),
    ("SUMIF", 0b10),
    ("AVERAGEIF", 0b10),
    ("COUNTIFS", 0xAAAA_AAAA_AAAA_AAAA),
    ("SUMIFS", 0x5555_5555_5555_5554),
    ("AVERAGEIFS", 0x5555_5555_5555_5554),
    ("MINIFS", 0x5555_5555_5555_5554),
    ("MAXIFS", 0x5555_5555_5555_5554),
    // stat.rs: RANK number/order, k of LARGE/SMALL/PERCENTILE/QUARTILE.
    ("RANK", 0b101),
    ("RANK.EQ", 0b101),
    ("RANK.AVG", 0b101),
    ("LARGE", 0b10),
    ("SMALL", 0b10),
    ("PERCENTILE", 0b10),
    ("PERCENTILE.INC", 0b10),
    ("PERCENTILE.EXC", 0b10),
    ("QUARTILE", 0b10),
    ("QUARTILE.INC", 0b10),
    ("QUARTILE.EXC", 0b10),
];

/// Bit mask of the parameters of `name` whose multi-cell references a spilling formula passes
/// as arrays (0 when it has none). Only the first 64 arguments; see [`array_param`].
pub(crate) fn array_params(name: &str) -> u64 {
    ARRAY_PARAMS
        .iter()
        .find(|(n, _)| *n == name)
        .map_or(0, |(_, m)| *m)
}

/// Whether argument `i` of `name` is listed in [`ARRAY_PARAMS`]. Past the 64 bits of the mask
/// the pattern of its top two bits repeats, so the alternating criteria of the `*IFS` functions
/// (up to 255 arguments) are covered; other masks have those bits clear. This is the rule of
/// vg-fn's `util::mask_bit` (vg-formula does not depend on vg-fn); the
/// `array_param_matches_vg_fn_mask_bit` test in `eval.rs` checks they agree.
pub(crate) fn array_param(name: &str, i: usize) -> bool {
    let bit = if i < 64 { i } else { 62 + i % 2 };
    array_params(name) & (1 << bit) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_param_positions() {
        assert!(array_param("COUNTIF", 1) && !array_param("COUNTIF", 0));
        assert!(array_param("VLOOKUP", 0) && array_param("VLOOKUP", 2));
        assert!(!array_param("VLOOKUP", 1) && !array_param("VLOOKUP", 64));
        // The *IFS criteria alternate up to the 255-argument limit.
        for i in [1, 3, 63, 65, 253] {
            assert!(array_param("COUNTIFS", i), "COUNTIFS {i}");
            assert!(!array_param("COUNTIFS", i - 1), "COUNTIFS {}", i - 1);
            assert!(array_param("SUMIFS", i + 1), "SUMIFS {}", i + 1);
            assert!(!array_param("SUMIFS", i), "SUMIFS {i}");
        }
        assert!(!array_param("SUMIFS", 0) && !array_param("SUM", 3));
    }
}
