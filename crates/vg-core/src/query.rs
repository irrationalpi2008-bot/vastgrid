//! Parameter and result types for sort / filter / search / stats. Algorithms live in vg-query.
use crate::addr::Col;
use crate::table::ColType;
use crate::value::Value;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Pred {
    Cmp(Col, CmpOp, Value),
    Contains {
        col: Col,
        needle: String,
        case_sensitive: bool,
    },
    StartsWith(Col, String),
    /// Excel wildcards: ? * ~ escape; case-insensitive.
    Wildcard(Col, String),
    /// true = blank cells only, false = non-blank only.
    Blank(Col, bool),
    InList(Col, Vec<String>),
    TopN {
        col: Col,
        n: u64,
        largest: bool,
    },
    And(Vec<Pred>),
    Or(Vec<Pred>),
    Not(Box<Pred>),
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum SortKind {
    #[default]
    Auto,
    Number,
    Text,
    Date,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SortKey {
    pub col: Col,
    pub descending: bool,
    pub kind: SortKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    pub needle: String,
    pub case_sensitive: bool,
    pub whole_cell: bool,
    pub col: Option<Col>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HistBin {
    pub lo: f64,
    pub hi: f64,
    pub count: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnStats {
    pub inferred: ColType,
    pub count: u64,
    pub blanks: u64,
    pub numeric: u64,
    pub text: u64,
    pub bools: u64,
    pub errors: u64,
    pub min: Option<Value>,
    pub max: Option<Value>,
    pub sum: f64,
    pub mean: Option<f64>,
    pub stddev: Option<f64>,
    pub distinct: u64,
    /// true if `distinct` is exact, false if a HyperLogLog estimate.
    pub distinct_exact: bool,
    /// [min, q1, median, q3, max], approximate (t-digest style) for large columns.
    pub quantiles: Option<[f64; 5]>,
    /// Top 10 values by frequency (Misra-Gries / space-saving).
    pub top: Vec<(String, u64)>,
    /// 20 equal-width bins between min and max.
    pub hist: Vec<HistBin>,
    pub min_len: u32,
    pub max_len: u32,
    /// Set while a partial result is being streamed.
    pub partial: bool,
}

/// Status-bar summary of a selection (Excel-style Sum / Average / Count).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RangeSummary {
    pub count: u64,
    pub numeric: u64,
    pub sum: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// true when the scan was capped (huge selection) and the numbers are a sample.
    pub approximate: bool,
}
