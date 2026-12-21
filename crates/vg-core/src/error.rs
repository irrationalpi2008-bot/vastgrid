use std::fmt;

#[derive(Debug)]
pub enum CoreError {
    Io(std::io::Error),
    Parse(String),
    Unsupported(String),
    Cancelled,
}

pub type Result<T> = std::result::Result<T, CoreError>;

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CoreError::Io(e) => write!(f, "io error: {e}"),
            CoreError::Parse(s) => write!(f, "parse error: {s}"),
            CoreError::Unsupported(s) => write!(f, "unsupported: {s}"),
            CoreError::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for CoreError {}

impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        CoreError::Io(e)
    }
}
