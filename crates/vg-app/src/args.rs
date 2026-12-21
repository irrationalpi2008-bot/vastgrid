//! Command line: `vastgrid [FILE] [--demo [ROWS] [COLS]]`.
use std::path::PathBuf;
use vg_core::Col;

/// Default demo size: 1M rows x 26 columns (`--demo` without numbers).
pub const DEFAULT_DEMO: (u64, Col) = (1_000_000, 26);

pub const USAGE: &str = "usage: vastgrid [FILE] [--demo [ROWS] [COLS]]\n\n  FILE            CSV, TSV or XLSX file to open\n  --demo          open a procedural demo table (default 1,000,000 x 26)\n  --help          show this help\n  --version       show the version";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub file: Option<PathBuf>,
    pub demo: Option<(u64, Col)>,
}

/// What the command line asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    Run(Args),
    Help,
    Version,
}

fn number(s: &str) -> Option<u64> {
    let digits: String = s.chars().filter(|c| *c != '_' && *c != ',').collect();
    let (num, mult) = match digits.chars().last()? {
        'k' | 'K' => (&digits[..digits.len() - 1], 1_000),
        'm' | 'M' => (&digits[..digits.len() - 1], 1_000_000),
        _ => (digits.as_str(), 1),
    };
    num.parse::<u64>().ok()?.checked_mul(mult)
}

/// Parses arguments (without the program name). Numbers accept `_`, `,` and `k`/`M` suffixes.
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Parsed, String> {
    let mut out = Args::default();
    let mut it = args.into_iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            "--demo" => {
                let mut nums = Vec::new();
                while nums.len() < 2 {
                    match it.peek().and_then(|s| number(s)) {
                        Some(n) => {
                            nums.push(n);
                            it.next();
                        }
                        None => break,
                    }
                }
                let rows = nums.first().copied().unwrap_or(DEFAULT_DEMO.0);
                let cols = nums.get(1).copied().unwrap_or(DEFAULT_DEMO.1 as u64);
                if cols == 0 || cols > vg_core::MAX_COLS_XLSX as u64 {
                    return Err(format!(
                        "--demo COLS must be between 1 and {}",
                        vg_core::MAX_COLS_XLSX
                    ));
                }
                out.demo = Some((rows, cols as Col));
            }
            s if s.starts_with('-') && s.len() > 1 => {
                return Err(format!("unknown option '{s}'\n\n{USAGE}"))
            }
            _ => {
                if out.file.is_some() {
                    return Err(format!("only one FILE can be opened\n\n{USAGE}"));
                }
                out.file = Some(PathBuf::from(a));
            }
        }
    }
    Ok(Parsed::Run(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Parsed, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses() {
        assert_eq!(p(&[]), Ok(Parsed::Run(Args::default())));
        assert_eq!(
            p(&["--demo"]),
            Ok(Parsed::Run(Args {
                file: None,
                demo: Some(DEFAULT_DEMO)
            }))
        );
        assert_eq!(
            p(&["--demo", "100000000", "30"]),
            Ok(Parsed::Run(Args {
                file: None,
                demo: Some((100_000_000, 30))
            }))
        );
        assert_eq!(
            p(&["--demo", "100M", "data.csv"]),
            Ok(Parsed::Run(Args {
                file: Some("data.csv".into()),
                demo: Some((100_000_000, 26))
            }))
        );
        assert_eq!(
            p(&["1_000.csv"]),
            Ok(Parsed::Run(Args {
                file: Some("1_000.csv".into()),
                demo: None
            }))
        );
        assert_eq!(p(&["--help"]), Ok(Parsed::Help));
        assert_eq!(p(&["-V"]), Ok(Parsed::Version));
        assert!(p(&["--bogus"]).is_err());
        assert!(p(&["a", "b"]).is_err());
        assert!(p(&["--demo", "10", "0"]).is_err());
        assert_eq!(number("2k"), Some(2000));
        assert_eq!(number("1,000"), Some(1000));
        assert_eq!(number("x"), None);
    }
}
