//! Tokenizer for the file dialect of Excel formulas (no leading '=', comma separators).
use crate::ParseError;
use vg_core::ErrorKind;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Tok {
    Num(f64),
    Str(String),
    Err(ErrorKind),
    /// Identifier-like run: cell refs, names, function names, TRUE/FALSE, `$A`, `$1`.
    Word(String),
    /// A structured (table) reference: `Table1[...]` (the table name immediately followed by a
    /// bracket group) or an unqualified `[...]` (also an optional LAMBDA parameter `[name]`).
    /// `body` is the text between the outer brackets, escapes (`'`) kept.
    Struct {
        table: Option<String>,
        body: String,
    },
    /// Sheet prefix (`Sheet1!` or `'My Sheet'!`), unquoted/unescaped name.
    Sheet(String),
    /// Sheet prefix of an external reference: `[1]Sheet1!`, `'[1]My Sheet'!`, `[1]!`,
    /// `'C:\dir\[Book2.xlsx]Sheet1'!`, `[1]Jan:Mar!`. `sheet` is None for `[1]!`.
    ExtSheet {
        book: crate::ExtBook,
        sheet: Option<String>,
        /// Last sheet of a 3D prefix (`[1]Jan:Mar!`).
        sheet_end: Option<String>,
    },
    /// 3D sheet prefix (`Sheet1:Sheet3!` or `'Jan 2024:Mar 2024'!`): first and last sheet,
    /// unquoted/unescaped. Sheet names cannot contain ':', so a quoted prefix with one is 3D.
    Sheets(String, String),
    /// Single punctuation / operator: one of `+ - * / ^ & = < > % : , ; ( ) { } @`
    /// or the two-char operators `<= >= <>` (encoded as `L G N`).
    Op(char),
    Eof,
}

#[derive(Clone, Debug)]
pub(crate) struct Token {
    pub t: Tok,
    /// Byte span in the source.
    pub start: usize,
    pub end: usize,
    /// Whitespace immediately precedes the token (intersection operator detection).
    pub ws: bool,
}

fn is_word_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '\\' || c == '$'
}

pub(crate) fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.' || c == '$' || c == '\\' || c == '?'
}

fn err(msg: &str, pos: usize) -> ParseError {
    ParseError {
        msg: msg.to_string(),
        pos,
    }
}

/// Tokenizes the whole formula. Never panics.
pub(crate) fn lex(src: &str) -> Result<Vec<Token>, ParseError> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut ws = false;
    while i < b.len() {
        let c = match src[i..].chars().next() {
            Some(c) => c,
            None => break,
        };
        let start = i;
        if c.is_whitespace() {
            ws = true;
            i += c.len_utf8();
            continue;
        }
        let t = if c.is_ascii_digit()
            || (c == '.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            let (n, end) = lex_number(src, i)?;
            i = end;
            Tok::Num(n)
        } else if c == '"' {
            let mut s = String::new();
            i += 1;
            loop {
                match src[i..].chars().next() {
                    None => return Err(err("unterminated string", start)),
                    Some('"') => {
                        if b.get(i + 1) == Some(&b'"') {
                            s.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    }
                    Some(ch) => {
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            Tok::Str(s)
        } else if c == '\'' {
            let mut s = String::new();
            i += 1;
            loop {
                match src[i..].chars().next() {
                    None => return Err(err("unterminated sheet name", start)),
                    Some('\'') => {
                        if b.get(i + 1) == Some(&b'\'') {
                            s.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    }
                    Some(ch) => {
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            if b.get(i) != Some(&b'!') {
                return Err(err("expected '!' after quoted sheet name", i));
            }
            i += 1;
            if s.is_empty() {
                return Err(err("empty sheet name", start));
            }
            // A quoted prefix with '[' is an external reference (checked before ':': its
            // ':' makes a 3D prefix into the other workbook); only then does a ':' make a
            // 3D prefix of this workbook (sheet names cannot hold one).
            if let Some((book, sheet, sheet_end)) =
                split_ext_quoted(&s).map_err(|m| err(m, start))?
            {
                Tok::ExtSheet {
                    book,
                    sheet,
                    sheet_end,
                }
            } else {
                match s.split_once(':') {
                    Some((a, b)) => {
                        if a.is_empty() || b.is_empty() || b.contains(':') {
                            return Err(err("invalid 3D sheet range", start));
                        }
                        Tok::Sheets(a.to_string(), b.to_string())
                    }
                    None => Tok::Sheet(s),
                }
            }
        } else if c == '#' {
            let rest = &src[i..];
            let mut best: Option<(ErrorKind, usize)> = None;
            for k in ALL_ERRORS {
                let s = k.as_str();
                if rest.len() >= s.len()
                    && rest.is_char_boundary(s.len())
                    && rest[..s.len()].eq_ignore_ascii_case(s)
                    && best.is_none_or(|(_, l)| s.len() > l)
                {
                    best = Some((k, s.len()));
                }
            }
            match best {
                Some((k, l)) => {
                    i += l;
                    Tok::Err(k)
                }
                // Not an error literal: the spill-range operator of `A1#`.
                None => {
                    i += 1;
                    Tok::Op('#')
                }
            }
        } else if c == '[' {
            // Unqualified structured reference `[Col]`, `[@Col]`, `[[#Headers],[Col]]`, or an
            // optional LAMBDA parameter `[name]` (told apart by the parser).
            let end = bracket_end(src, i).ok_or_else(|| err("unclosed '['", start))?;
            let body = src[i + 1..end - 1].to_string();
            if let Some((tok, after)) = ext_prefix(src, &body, end).map_err(|m| err(m, start))? {
                i = after;
                tok
            } else {
                i = end;
                Tok::Struct { table: None, body }
            }
        } else if is_word_start(c) {
            let mut j = i;
            while let Some(ch) = src[j..].chars().next() {
                if is_word_char(ch) {
                    j += ch.len_utf8();
                } else {
                    break;
                }
            }
            let w = &src[i..j];
            i = j;
            if b.get(i) == Some(&b'[') {
                // `Table1[...]`: a structured reference. Excel refuses table names that read
                // as references (`R`, `C`, `RC`, `R2C3`, `A1`): `RC[2]` is R1C1 notation.
                if ref_like(w) {
                    return Err(err("a table name cannot look like a cell reference", start));
                }
                let end = bracket_end(src, i).ok_or_else(|| err("unclosed '['", i))?;
                let body = src[i + 1..end - 1].to_string();
                i = end;
                Tok::Struct {
                    table: Some(w.to_string()),
                    body,
                }
            } else if b.get(i) == Some(&b'!') {
                // No sheet name can hold a backslash; quoted, it would be a workbook's path.
                if w.contains('\\') {
                    return Err(err("a sheet name cannot contain '\\'", start));
                }
                i += 1;
                Tok::Sheet(w.to_string())
            } else if let Some((w2, end)) = sheet_range_end(src, w, i) {
                // `Sheet1:Sheet3!`: a 3D prefix of two names that need no quotes.
                let t = Tok::Sheets(w.to_string(), w2.to_string());
                i = end;
                t
            } else {
                Tok::Word(w.to_string())
            }
        } else {
            let two = |a: u8, x: u8| b.get(i) == Some(&a) && b.get(i + 1) == Some(&x);
            let t = if two(b'<', b'=') {
                i += 2;
                'L'
            } else if two(b'>', b'=') {
                i += 2;
                'G'
            } else if two(b'<', b'>') {
                i += 2;
                'N'
            } else {
                match c {
                    '+' | '-' | '*' | '/' | '^' | '&' | '=' | '<' | '>' | '%' | ':' | ',' | ';'
                    | '(' | ')' | '{' | '}' | '@' => {
                        i += 1;
                        c
                    }
                    _ => return Err(err(&format!("unexpected character '{c}'"), start)),
                }
            };
            Tok::Op(t)
        };
        out.push(Token {
            t,
            start,
            end: i,
            ws,
        });
        ws = false;
    }
    out.push(Token {
        t: Tok::Eof,
        start: src.len(),
        end: src.len(),
        ws,
    });
    Ok(out)
}

/// The book of an external reference from the text in its brackets (and the directory
/// before them): a plain number is the link's position, anything else a file name.
fn ext_book(dir: &str, body: &str) -> crate::ExtBook {
    match body.parse::<u32>() {
        Ok(n) if dir.is_empty() && !body.is_empty() && body.bytes().all(|c| c.is_ascii_digit()) => {
            crate::ExtBook::Index(n)
        }
        _ => crate::ExtBook::File {
            dir: dir.to_string(),
            name: body.to_string(),
        },
    }
}

/// Characters that let a path in a formula pretend to be something else: control characters
/// (C0, DEL, C1) and the bidirectional overrides, embeddings, isolates and marks.
pub(crate) fn has_spoofing_chars(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                | '\u{200E}' | '\u{200F}' | '\u{061C}')
    })
}

/// `C:\dir\Book2.xlsx` (the quoted prefix of a name in that workbook). A path has a directory
/// separator, which no sheet name can hold (Excel forbids `\` and `/`), so it is never a
/// sheet of this workbook, whatever its extension: a sheet named `data.xlsx` stays a sheet.
fn file_prefix(path: &str) -> Option<crate::ExtBook> {
    if has_spoofing_chars(path) {
        return None;
    }
    let cut = path.rfind(['/', '\\'])? + 1;
    let name = &path[cut..];
    (!name.is_empty()).then(|| crate::ExtBook::File {
        dir: path[..cut].to_string(),
        name: name.to_string(),
    })
}

/// A quoted sheet prefix that names another workbook: `dir[book]sheet` (Excel never allows
/// `[` or `]` in a sheet name) or the bare file `dir\book.xlsx` of a name (`sheet` None).
/// `Ok(None)`: an ordinary sheet name. A sheet range (`[1]A:B`, a 3D reference into another
/// workbook) gives its two sheets; spoofing characters are errors.
type ExtQuoted = Option<(crate::ExtBook, Option<String>, Option<String>)>;
fn split_ext_quoted(s: &str) -> Result<ExtQuoted, &'static str> {
    let Some(open) = s.find('[') else {
        return Ok(file_prefix(s).map(|b| (b, None, None)));
    };
    let Some(close) = s[open..].find(']').map(|i| open + i) else {
        return Ok(None);
    };
    let sheet = &s[close + 1..];
    if sheet.contains(['[', ']']) {
        return Ok(None);
    }
    if has_spoofing_chars(s) {
        return Err("control or direction-changing characters in an external workbook path");
    }
    let book = ext_book(&s[..open], &s[open + 1..close]);
    if let Some((a, b)) = sheet.split_once(':') {
        if a.is_empty() || b.is_empty() || b.contains(':') {
            return Err("invalid 3D sheet range");
        }
        return Ok(Some((book, Some(a.to_string()), Some(b.to_string()))));
    }
    let sheet = (!sheet.is_empty()).then(|| sheet.to_string());
    Ok(Some((book, sheet, None)))
}

/// An unquoted external prefix after the bracket group `body` that ends at `end`:
/// `[1]Sheet1!`, `[1]Sheet1:Sheet3!` (a 3D prefix) or `[1]!`. Returns the token and the offset
/// after the `!`.
fn ext_prefix(src: &str, body: &str, end: usize) -> Result<Option<(Tok, usize)>, &'static str> {
    if body.is_empty() || body.contains(['[', ']', '\'']) || has_spoofing_chars(body) {
        return Ok(None);
    }
    let b = src.as_bytes();
    if b.get(end) == Some(&b'!') {
        let book = ext_book("", body);
        let t = Tok::ExtSheet {
            book,
            sheet: None,
            sheet_end: None,
        };
        return Ok(Some((t, end + 1)));
    }
    let word_end = |from: usize| {
        let mut j = from;
        while let Some(ch) = src[j..].chars().next() {
            if is_word_char(ch) && ch != '$' && ch != '?' {
                j += ch.len_utf8();
            } else {
                break;
            }
        }
        j
    };
    let j = word_end(end);
    if j > end && b.get(j) == Some(&b'!') {
        let book = ext_book("", body);
        let sheet = Some(src[end..j].to_string());
        let t = Tok::ExtSheet {
            book,
            sheet,
            sheet_end: None,
        };
        return Ok(Some((t, j + 1)));
    }
    if j > end && b.get(j) == Some(&b':') {
        let k = word_end(j + 1);
        if k > j + 1 && b.get(k) == Some(&b'!') {
            let t = Tok::ExtSheet {
                book: ext_book("", body),
                sheet: Some(src[end..j].to_string()),
                sheet_end: Some(src[j + 1..k].to_string()),
            };
            return Ok(Some((t, k + 1)));
        }
    }
    Ok(None)
}

/// For the word `w` that ends at `i`: when `:name!` follows immediately (`Sheet1:Sheet3!`)
/// and neither name would need quotes (so `A1:Sheet2!B2` stays a range between a cell and a
/// sheet-qualified cell), the second name and the end of the `!`.
fn sheet_range_end<'s>(src: &'s str, w: &str, i: usize) -> Option<(&'s str, usize)> {
    if src.as_bytes().get(i) != Some(&b':') {
        return None;
    }
    let j0 = i + 1;
    let first = src[j0..].chars().next()?;
    if !is_word_start(first) {
        return None;
    }
    let mut j = j0;
    while let Some(ch) = src[j..].chars().next() {
        if is_word_char(ch) {
            j += ch.len_utf8();
        } else {
            break;
        }
    }
    let w2 = &src[j0..j];
    if src.as_bytes().get(j) != Some(&b'!')
        || crate::parse::needs_quote(w)
        || crate::parse::needs_quote(w2)
    {
        return None;
    }
    Some((w2, j + 1))
}

/// End (exclusive) of the bracket group starting with the `[` at `i`, nested groups included;
/// `'` escapes the character after it (`[Price '[USD']]`). None when it is not closed.
pub(crate) fn bracket_end(src: &str, i: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut it = src[i..].char_indices();
    while let Some((k, ch)) = it.next() {
        match ch {
            '\'' => {
                it.next()?;
            }
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + k + 1);
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) const ALL_ERRORS: [ErrorKind; 14] = [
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

fn lex_number(src: &str, start: usize) -> Result<(f64, usize), ParseError> {
    let b = src.as_bytes();
    let mut i = start;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let ds = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > ds {
            i = j;
        }
    }
    let text = &src[start..i];
    let n: f64 = text.parse().map_err(|_| err("invalid number", start))?;
    if !n.is_finite() {
        return Err(err("number out of range", start));
    }
    Ok((n, i))
}

/// Whether `w` reads as a reference within Excel's grid (columns up to `XFD` = 16384, rows
/// up to 1048576): A1 (`B12`, `XFD1`, but not `XYZ1` or `A9999999`) or R1C1 (`R`, `C`,
/// `RC`, `R2`, `C3`, `R2C3`): not a valid table name.
fn ref_like(w: &str) -> bool {
    const ROWS: u64 = 1 << 20;
    const COLS: u64 = 1 << 14;
    let u = w.to_ascii_uppercase();
    let b = u.as_bytes();
    // The number `s` spells (all digits, at most `max`); empty is `Some(None)`.
    let num = |s: &[u8], max: u64| -> Option<Option<u64>> {
        if s.is_empty() {
            return Some(None);
        }
        if !s.iter().all(u8::is_ascii_digit) || s.len() > 8 {
            return None;
        }
        let n = std::str::from_utf8(s).ok()?.parse::<u64>().ok()?;
        (1..=max).contains(&n).then_some(Some(n))
    };
    let letters = b.iter().take_while(|c| c.is_ascii_uppercase()).count();
    // At most four letters: enough to tell a column from a longer word, and it cannot overflow.
    let col = b[..letters.min(4)]
        .iter()
        .fold(0u64, |n, c| n * 26 + u64::from(c - b'A' + 1));
    let a1 = (1..=3).contains(&letters)
        && col <= COLS
        && matches!(num(&b[letters..], ROWS), Some(Some(_)));
    let r1c1 = match b.first() {
        Some(b'R') => {
            let rest = &b[1..];
            let n = rest.iter().take_while(|c| c.is_ascii_digit()).count();
            num(&rest[..n], ROWS).is_some()
                && match rest.get(n) {
                    None => true,
                    Some(b'C') => num(&rest[n + 1..], COLS).is_some(),
                    Some(_) => false,
                }
        }
        Some(b'C') => num(&b[1..], COLS).is_some(),
        _ => false,
    };
    a1 || r1c1
}
