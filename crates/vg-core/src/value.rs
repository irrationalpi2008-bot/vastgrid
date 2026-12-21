use std::borrow::Cow;
use std::sync::Arc;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ErrorKind {
    Null,
    Div0,
    Value,
    Ref,
    Name,
    Num,
    NA,
    GettingData,
    Spill,
    Calc,
    Field,
    Blocked,
    Unknown,
    Connect,
}

impl ErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ErrorKind::Null => "#NULL!",
            ErrorKind::Div0 => "#DIV/0!",
            ErrorKind::Value => "#VALUE!",
            ErrorKind::Ref => "#REF!",
            ErrorKind::Name => "#NAME?",
            ErrorKind::Num => "#NUM!",
            ErrorKind::NA => "#N/A",
            ErrorKind::GettingData => "#GETTING_DATA",
            ErrorKind::Spill => "#SPILL!",
            ErrorKind::Calc => "#CALC!",
            ErrorKind::Field => "#FIELD!",
            ErrorKind::Blocked => "#BLOCKED!",
            ErrorKind::Unknown => "#UNKNOWN!",
            ErrorKind::Connect => "#CONNECT!",
        }
    }
    /// Case-insensitive parse of "#N/A", "#DIV/0!", ...
    pub fn parse(s: &str) -> Option<ErrorKind> {
        const ALL: [ErrorKind; 14] = [
            ErrorKind::Null,
            ErrorKind::Div0,
            ErrorKind::Value,
            ErrorKind::Ref,
            ErrorKind::Name,
            ErrorKind::Num,
            ErrorKind::NA,
            ErrorKind::GettingData,
            ErrorKind::Spill,
            ErrorKind::Calc,
            ErrorKind::Field,
            ErrorKind::Blocked,
            ErrorKind::Unknown,
            ErrorKind::Connect,
        ];
        ALL.into_iter().find(|k| k.as_str().eq_ignore_ascii_case(s))
    }
    /// ERROR.TYPE codes; None for errors ERROR.TYPE reports as #N/A.
    pub fn error_type_code(&self) -> Option<u8> {
        match self {
            ErrorKind::Null => Some(1),
            ErrorKind::Div0 => Some(2),
            ErrorKind::Value => Some(3),
            ErrorKind::Ref => Some(4),
            ErrorKind::Name => Some(5),
            ErrorKind::Num => Some(6),
            ErrorKind::NA => Some(7),
            ErrorKind::GettingData => Some(8),
            ErrorKind::Spill => Some(9),
            ErrorKind::Calc => Some(14),
            _ => None,
        }
    }
}

/// Owned cell value used by edits, formulas and stats.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Value {
    #[default]
    Empty,
    Number(f64),
    Bool(bool),
    Text(Arc<str>),
    Error(ErrorKind),
    /// Only produced by array constants / array-native functions; never stored in a table.
    Array(Arc<ArrayVal>),
}

/// Row-major 2-D array.
#[derive(Clone, Debug, PartialEq)]
pub struct ArrayVal {
    pub rows: u32,
    pub cols: u32,
    pub data: Vec<Value>,
}

/// Zero-copy borrowed cell as handed out by `TableSource::read`.
#[derive(Clone, Debug, PartialEq)]
pub enum Raw<'a> {
    Empty,
    Text(Cow<'a, str>),
    Number(f64),
    Bool(bool),
    Error(ErrorKind),
}

impl Raw<'_> {
    pub fn to_value(&self) -> Value {
        match self {
            Raw::Empty => Value::Empty,
            Raw::Text(s) => Value::Text(Arc::from(&**s)),
            Raw::Number(n) => Value::Number(*n),
            Raw::Bool(b) => Value::Bool(*b),
            Raw::Error(e) => Value::Error(*e),
        }
    }
}

impl<'a> From<&'a Value> for Raw<'a> {
    fn from(v: &'a Value) -> Self {
        match v {
            Value::Empty => Raw::Empty,
            Value::Number(n) => Raw::Number(*n),
            Value::Bool(b) => Raw::Bool(*b),
            Value::Text(s) => Raw::Text(Cow::Borrowed(s)),
            Value::Error(e) => Raw::Error(*e),
            Value::Array(_) => Raw::Error(ErrorKind::Value),
        }
    }
}
