//! Reference shifting (copy/fill/shared formulas), precedents and volatility.
use crate::lexer::{lex, Tok};
use crate::parse::{
    col_text, parse_cell_word, parse_col_axis, parse_row_axis, row_text, MAX_COL, MAX_ROW,
};
use crate::{Axis, Expr, ParseError, RefExpr, RefKind};
use vg_core::{ErrorKind, FnFlags, Registry};

fn shift_axis(a: Axis, d: i64, max: u64) -> Option<Axis> {
    if a.abs || d == 0 {
        return Some(a);
    }
    let v = a.idx as i128 + d as i128;
    (v >= 0 && v <= max as i128).then_some(Axis {
        idx: v as u64,
        abs: false,
    })
}

/// Shifts one reference; None when any part leaves the grid.
pub(crate) fn shift_ref_kind(k: &RefKind, dr: i64, dc: i64) -> Option<RefKind> {
    Some(match k {
        RefKind::Cell { row, col } => RefKind::Cell {
            row: shift_axis(*row, dr, MAX_ROW)?,
            col: shift_axis(*col, dc, MAX_COL)?,
        },
        RefKind::Range { r0, c0, r1, c1 } => RefKind::Range {
            r0: shift_axis(*r0, dr, MAX_ROW)?,
            c0: shift_axis(*c0, dc, MAX_COL)?,
            r1: shift_axis(*r1, dr, MAX_ROW)?,
            c1: shift_axis(*c1, dc, MAX_COL)?,
        },
        RefKind::Cols { c0, c1 } => RefKind::Cols {
            c0: shift_axis(*c0, dc, MAX_COL)?,
            c1: shift_axis(*c1, dc, MAX_COL)?,
        },
        RefKind::Rows { r0, r1 } => RefKind::Rows {
            r0: shift_axis(*r0, dr, MAX_ROW)?,
            r1: shift_axis(*r1, dr, MAX_ROW)?,
        },
    })
}

pub(crate) fn shift_expr(e: &Expr, dr: i64, dc: i64) -> Expr {
    match e {
        Expr::Ref(r) => match shift_ref_kind(&r.kind, dr, dc) {
            Some(kind) => Expr::Ref(r.with_kind(kind)),
            None => Expr::Err(ErrorKind::Ref),
        },
        Expr::Unary(op, x) => Expr::Unary(*op, Box::new(shift_expr(x, dr, dc))),
        Expr::Percent(x) => Expr::Percent(Box::new(shift_expr(x, dr, dc))),
        Expr::Binary(op, a, b) => Expr::Binary(
            *op,
            Box::new(shift_expr(a, dr, dc)),
            Box::new(shift_expr(b, dr, dc)),
        ),
        Expr::Call { name, args } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(|a| shift_expr(a, dr, dc)).collect(),
        },
        Expr::Array(rows) => Expr::Array(
            rows.iter()
                .map(|r| r.iter().map(|x| shift_expr(x, dr, dc)).collect())
                .collect(),
        ),
        Expr::Invoke(f, args) => Expr::Invoke(
            Box::new(shift_expr(f, dr, dc)),
            args.iter().map(|a| shift_expr(a, dr, dc)).collect(),
        ),
        other => other.clone(),
    }
}

/// Token-level shifting that preserves the original text (spacing, parentheses, case of
/// function names, strings) and rewrites only reference tokens.
pub(crate) fn shift_formula(src: &str, dr: i64, dc: i64) -> Result<String, ParseError> {
    // Validate the formula first so callers get a ParseError for garbage.
    crate::parse::parse(
        src,
        &crate::ParseCtx {
            sheet: vg_core::SheetId(0),
            sheet_names: Vec::new(),
        },
    )?;
    let toks = lex(src)?;
    let mut out = String::with_capacity(src.len() + 8);
    let mut last = 0usize;
    let mut i = 0usize;
    let n = toks.len();
    let text = |k: usize| &src[toks[k].start..toks[k].end];
    let is_colon = |k: usize| k < n && toks[k].t == Tok::Op(':') && !toks[k].ws;
    let not_call = |k: usize| k + 1 >= n || toks[k + 1].t != Tok::Op('(');
    while i < n {
        // Candidate start (a sheet prefix is kept verbatim).
        let start_ref = if matches!(toks[i].t, Tok::Sheet(_) | Tok::Sheets(..)) {
            i + 1
        } else {
            i
        };
        if start_ref >= n {
            break;
        }
        let word = |k: usize| -> Option<&str> {
            match &toks[k].t {
                Tok::Word(_) | Tok::Num(_) => Some(text(k)),
                _ => None,
            }
        };
        let mut replaced: Option<(usize, String)> = None; // (end token index exclusive, text)
        if let Some(w) = word(start_ref) {
            let pair = is_colon(start_ref + 1)
                && start_ref + 2 < n
                && !toks[start_ref + 2].ws
                && not_call(start_ref + 2);
            let w2 = if pair { word(start_ref + 2) } else { None };
            if matches!(toks[start_ref].t, Tok::Word(_)) && not_call(start_ref) {
                if let Some((r0, c0)) = parse_cell_word(w) {
                    if let Some((r1, c1)) = w2.and_then(parse_cell_word) {
                        let k = RefKind::Range { r0, c0, r1, c1 };
                        replaced = Some((start_ref + 3, render(&k, dr, dc)));
                    } else {
                        let k = RefKind::Cell { row: r0, col: c0 };
                        replaced = Some((start_ref + 1, render(&k, dr, dc)));
                    }
                } else if let (Some(c0), Some(c1)) =
                    (parse_col_axis(w), w2.and_then(parse_col_axis))
                {
                    let k = RefKind::Cols { c0, c1 };
                    replaced = Some((start_ref + 3, render(&k, dr, dc)));
                }
            }
            if replaced.is_none() {
                if let (Some(r0), Some(r1)) = (parse_row_axis(w), w2.and_then(parse_row_axis)) {
                    let k = RefKind::Rows { r0, r1 };
                    replaced = Some((start_ref + 3, render(&k, dr, dc)));
                }
            }
        }
        match replaced {
            Some((end, t)) => {
                out.push_str(&src[last..toks[start_ref].start]);
                out.push_str(&t);
                last = toks[end - 1].end;
                i = end;
            }
            None => i = start_ref.max(i) + 1,
        }
    }
    out.push_str(&src[last..]);
    Ok(out)
}

fn render(k: &RefKind, dr: i64, dc: i64) -> String {
    match shift_ref_kind(k, dr, dc) {
        None => "#REF!".to_string(),
        Some(RefKind::Cell { row, col }) => format!("{}{}", col_text(col), row_text(row)),
        Some(RefKind::Range { r0, c0, r1, c1 }) => format!(
            "{}{}:{}{}",
            col_text(c0),
            row_text(r0),
            col_text(c1),
            row_text(r1)
        ),
        Some(RefKind::Cols { c0, c1 }) => format!("{}:{}", col_text(c0), col_text(c1)),
        Some(RefKind::Rows { r0, r1 }) => format!("{}:{}", row_text(r0), row_text(r1)),
    }
}

pub(crate) fn precedents(e: &Expr) -> Vec<RefExpr> {
    let mut out = Vec::new();
    let mut st = vec![e];
    while let Some(e) = st.pop() {
        match e {
            Expr::Ref(r) => out.push(r.clone()),
            Expr::Unary(_, x) | Expr::Percent(x) => st.push(x),
            Expr::Binary(_, a, b) => {
                st.push(b);
                st.push(a);
            }
            Expr::Call { args, .. } => st.extend(args.iter().rev()),
            Expr::Invoke(f, args) => {
                st.extend(args.iter().rev());
                st.push(f);
            }
            Expr::Array(rows) => st.extend(rows.iter().flatten()),
            _ => {}
        }
    }
    out
}

/// Whether `e` has a 3D reference (`Sheet1:Sheet3!A1`).
pub(crate) fn has_3d(e: &Expr) -> bool {
    let mut st = vec![e];
    while let Some(e) = st.pop() {
        match e {
            Expr::Ref(r) if r.is_3d() => return true,
            Expr::Unary(_, x) | Expr::Percent(x) => st.push(x),
            Expr::Binary(_, a, b) => {
                st.push(a);
                st.push(b);
            }
            Expr::Call { args, .. } => st.extend(args.iter()),
            Expr::Invoke(f, args) => {
                st.push(f);
                st.extend(args.iter());
            }
            Expr::Array(rows) => st.extend(rows.iter().flatten()),
            _ => {}
        }
    }
    false
}

/// Names that are volatile regardless of the registry contents.
pub(crate) const VOLATILE_NAMES: [&str; 6] =
    ["NOW", "TODAY", "RAND", "RANDBETWEEN", "OFFSET", "INDIRECT"];

pub(crate) fn is_volatile(e: &Expr, reg: &Registry) -> bool {
    let mut st = vec![e];
    while let Some(e) = st.pop() {
        match e {
            Expr::Call { name, args } => {
                if VOLATILE_NAMES.contains(&name.as_str())
                    || reg
                        .get(name)
                        .is_some_and(|s| s.flags.contains(FnFlags::VOLATILE))
                {
                    return true;
                }
                st.extend(args.iter());
            }
            Expr::Unary(_, x) | Expr::Percent(x) => st.push(x),
            Expr::Binary(_, a, b) => {
                st.push(a);
                st.push(b);
            }
            Expr::Invoke(f, args) => {
                st.push(f);
                st.extend(args.iter());
            }
            Expr::Array(rows) => st.extend(rows.iter().flatten()),
            _ => {}
        }
    }
    false
}
