//! `GridModel` for one sheet: maps view rows to source rows, overlays edits, evaluates visible
//! formula cells on demand (viewport pull) and formats values with the cell's number format.
use crate::backend::Backend;
use crate::shared::{DocShared, Sheet};
use std::ops::Range;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use vg_core::TableSource as _;
use vg_core::{
    CellFlags, CellRef, CellWindow, Col, GridModel, HAlign, Raw, Row, RowAnchor, Shape, StyleId,
    StyleSheet, Value,
};

/// Text of a value without a number format (General for numbers is approximated by the
/// shortest round-trip representation; real formatting goes through the backend).
pub fn plain_text(v: &Value) -> String {
    match v {
        Value::Empty => String::new(),
        Value::Number(n) => {
            if n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{}", *n as i64)
            } else {
                format!("{n}")
            }
        }
        Value::Bool(true) => "TRUE".into(),
        Value::Bool(false) => "FALSE".into(),
        Value::Text(s) => s.to_string(),
        Value::Error(e) => e.as_str().into(),
        Value::Array(_) => "#VALUE!".into(),
    }
}

/// Number-format code of a source style, if not General.
pub fn style_code(styles: &StyleSheet, backend: &dyn Backend, style: StyleId) -> Option<Arc<str>> {
    if style == 0 {
        return None;
    }
    let id = styles.xf(style).numfmt_id;
    if id == 0 {
        return None;
    }
    styles
        .custom_code(id)
        .map(Arc::from)
        .or_else(|| backend.builtin_code(id).map(Arc::from))
}

/// Formats one value for display; returns the text and its flags/colour.
pub fn display(
    v: &Value,
    code: Option<&str>,
    backend: &dyn Backend,
    sys: vg_core::DateSystem,
) -> (String, CellFlags, Option<[u8; 3]>) {
    let mut flags = CellFlags::default();
    match v {
        Value::Empty => (String::new(), flags, None),
        Value::Text(s) => match code {
            // Only formats with a text section ('@' or a 4th section) change how text looks.
            Some(c) if c.contains('@') || c.matches(';').count() >= 3 => {
                let f = backend.format(v, c, sys);
                (f.text, flags, f.color)
            }
            _ => {
                if vg_query::parse_num(s).is_some() {
                    flags.insert(CellFlags::NUMBER);
                }
                (s.to_string(), flags, None)
            }
        },
        Value::Number(_) => {
            flags.insert(CellFlags::NUMBER);
            let f = backend.format(v, code.unwrap_or("General"), sys);
            (f.text, flags, f.color)
        }
        Value::Bool(_) => {
            flags.insert(CellFlags::CENTER);
            (plain_text(v), flags, None)
        }
        Value::Error(_) | Value::Array(_) => {
            flags.insert(CellFlags::ERROR);
            flags.insert(CellFlags::CENTER);
            (plain_text(v), flags, None)
        }
    }
}

fn blank_rows(out: &mut CellWindow, ncols: usize, n: u64) {
    for _ in 0..n as usize * ncols {
        out.push("", CellFlags::default());
    }
}

struct Pending {
    idx: usize,
    at: CellRef,
    code: Option<Arc<str>>,
    cached: Value,
}

impl Sheet {
    fn shared(&self) -> Option<Arc<DocShared>> {
        self.doc.upgrade()
    }

    fn push_cell(
        out: &mut CellWindow,
        text: &str,
        mut flags: CellFlags,
        color: Option<[u8; 3]>,
        styles: &StyleSheet,
        style: StyleId,
    ) {
        if style != 0 {
            let xf = styles.xf(style);
            if xf.bold {
                flags.insert(CellFlags::BOLD);
            }
            if xf.italic {
                flags.insert(CellFlags::ITALIC);
            }
            match xf.halign {
                HAlign::Left => flags.insert(CellFlags::LEFT),
                HAlign::Center => flags.insert(CellFlags::CENTER),
                HAlign::Right => flags.insert(CellFlags::RIGHT),
                HAlign::General => {}
            }
            out.push(text, flags);
            if let Some(c) = out.cells.last_mut() {
                c.color = color.or(xf.font_color);
                c.fill = xf.fill;
            }
        } else {
            out.push(text, flags);
            if let Some(c) = out.cells.last_mut() {
                c.color = color;
            }
        }
    }
}

impl GridModel for Sheet {
    fn shape(&self) -> Shape {
        let Ok(st) = self.state.read() else {
            return Shape::default();
        };
        let info = st.data.src.info();
        let (pad_rows, pad_cols) = self.pad;
        Shape {
            rows: st.view_len().max(pad_rows),
            cols: st.data.cols().max(pad_cols),
            rows_exact: info.rows_exact,
        }
    }

    fn col_header(&self, col: Col) -> String {
        self.data().header(col).into_owned()
    }

    fn epoch(&self) -> u64 {
        let base = self.epoch.load(Ordering::Relaxed);
        match self.state.read() {
            // While a CSV is indexing the row count grows without explicit bumps.
            Ok(st) if st.view.is_none() => {
                let info = st.data.src.info();
                if info.done {
                    base
                } else {
                    base + info.rows
                }
            }
            _ => base,
        }
    }

    fn fetch(&self, rows: Range<u64>, cols: Range<Col>, out: &mut CellWindow) {
        out.clear();
        let Some(doc) = self.shared() else { return };
        let backend = doc.backend.clone();
        let styles = doc.style_sheet();
        let sys = doc.date_system();
        let (data, logical, blocks) = {
            let Ok(st) = self.state.read() else { return };
            let logical: Vec<Row> = rows.clone().map(|r| st.logical_row(r)).collect();
            (st.data.clone(), logical, st.blocks.clone())
        };
        let ncols = cols.len();
        let mut pending: Vec<Pending> = Vec::new();
        let total_rows = data.rows();
        let mut i = 0;
        while i < logical.len() {
            // Maximal run of consecutive logical rows (one read call per run).
            let mut j = i + 1;
            while j < logical.len() && logical[j] == logical[j - 1] + 1 {
                j += 1;
            }
            let run = logical[i]..logical[j - 1] + 1;
            let mut seen = run.start;
            if run.start < total_rows {
                let _ = vg_core::TableSource::read(
                    &*data,
                    run.clone(),
                    cols.clone(),
                    &mut |r, cells| {
                        blank_rows(out, ncols, r.saturating_sub(seen));
                        for (k, raw) in cells.iter().enumerate() {
                            let c = cols.start + k as Col;
                            let edit = data.edit(r, c);
                            let block = blocks
                                .iter()
                                .rev()
                                .any(|b| b.range.contains(CellRef { row: r, col: c }));
                            let is_formula =
                                edit.is_some_and(|e| e.formula) || (edit.is_none() && block);
                            let style = data.style(r, c);
                            let code = data
                                .fmt_override(r, c)
                                .cloned()
                                .or_else(|| style_code(&styles, &*backend, style));
                            if is_formula {
                                pending.push(Pending {
                                    idx: out.cells.len(),
                                    at: CellRef { row: r, col: c },
                                    code,
                                    cached: edit.map_or(Value::Empty, |e| e.value.clone()),
                                });
                                let mut f = CellFlags::FORMULA;
                                if edit.is_some() {
                                    f.insert(CellFlags::EDITED);
                                }
                                Self::push_cell(out, "", f, None, &styles, style);
                                continue;
                            }
                            let v = match raw {
                                Raw::Empty => {
                                    Self::push_cell(
                                        out,
                                        "",
                                        CellFlags::default(),
                                        None,
                                        &styles,
                                        style,
                                    );
                                    continue;
                                }
                                Raw::Text(s) if code.is_none() => {
                                    let mut f = CellFlags::default();
                                    if vg_query::parse_num(s).is_some() {
                                        f.insert(CellFlags::NUMBER);
                                    }
                                    if edit.is_some() {
                                        f.insert(CellFlags::EDITED);
                                    }
                                    Self::push_cell(out, s, f, None, &styles, style);
                                    continue;
                                }
                                other => other.to_value(),
                            };
                            let (text, mut f, color) = display(&v, code.as_deref(), &*backend, sys);
                            if edit.is_some() {
                                f.insert(CellFlags::EDITED);
                            }
                            if data.formula(r, c).is_some() {
                                f.insert(CellFlags::FORMULA);
                            }
                            Self::push_cell(out, &text, f, color, &styles, style);
                        }
                        seen = r + 1;
                    },
                );
            }
            blank_rows(out, ncols, run.end.saturating_sub(seen));
            i = j;
        }
        if pending.is_empty() {
            return;
        }
        // Viewport pull: evaluate visible formula cells unless the engine is busy.
        let mut values: Vec<(Value, bool)> = Vec::with_capacity(pending.len());
        match doc.calc.try_lock() {
            Ok(mut calc) => {
                let p = doc.provider();
                for pc in &pending {
                    values.push((calc.f.ensure(&p, self.id, pc.at), false));
                }
            }
            Err(_) => values.extend(pending.iter().map(|pc| (pc.cached.clone(), true))),
        }
        for (pc, (v, stale)) in pending.iter().zip(values) {
            let (text, f, color) = display(&v, pc.code.as_deref(), &*backend, sys);
            let start = out.text.len() as u32;
            out.text.push_str(&text);
            if let Some(cell) = out.cells.get_mut(pc.idx) {
                cell.text_start = start;
                cell.text_len = text.len() as u32;
                cell.flags.insert(f);
                if stale {
                    cell.flags.insert(CellFlags::PENDING);
                }
                if color.is_some() {
                    cell.color = color;
                }
            }
        }
    }

    fn edit_text(&self, row: u64, col: Col) -> String {
        let Some(doc) = self.shared() else {
            return String::new();
        };
        let (data, r, block) = {
            let Ok(st) = self.state.read() else {
                return String::new();
            };
            let r = st.logical_row(row);
            (st.data.clone(), r, st.block_at(r, col).cloned())
        };
        // Formula text written before table columns were renamed or deleted reads with
        // their current names (`TableText`).
        let at = CellRef { row: r, col };
        let tt = doc.table_text_of(self.id);
        let show = |f: &str| -> String {
            let f = match &tt {
                Some((tt, ctx)) => tt.show(f, ctx, at),
                None => f.into(),
            };
            // `[1]Sheet1!A1` reads with the name of the linked file, as in Excel.
            format!("={}", doc.show_externals(&f))
        };
        if let Some(e) = data.edit(r, col) {
            return match e.input.strip_prefix('=').filter(|_| e.formula) {
                Some(f) => show(f),
                None => e.input.to_string(),
            };
        }
        // A spilled cell has no formula of its own; like Excel's formula bar, show the
        // anchor's (e.g. "=SEQUENCE(3)"). Editing it types over the spill and blocks it.
        if data.is_spilled(r, col) {
            let anchor = doc
                .calc
                .try_lock()
                .ok()
                .and_then(|c| c.f.spill_anchor(self.id, CellRef { row: r, col }));
            if let Some(a) = anchor {
                if let Some(e) = data.edit(a.row, a.col) {
                    return match e.input.strip_prefix('=').filter(|_| e.formula) {
                        Some(f) => show(f),
                        None => e.input.to_string(),
                    };
                }
                // An array formula stored in the source.
                if let Some(f) = data.formula(a.row, a.col) {
                    return show(&f);
                }
            }
            return String::new();
        }
        if let Some(b) = block {
            let engine_text = doc
                .calc
                .try_lock()
                .ok()
                .and_then(|c| c.f.formula_text(self.id, CellRef { row: r, col }));
            if let Some(t) = engine_text {
                return show(&t);
            }
            let d = r as i64 - b.range.r0 as i64;
            return match doc
                .backend
                .shift_formula(&b.anchor, d, col as i64 - b.range.c0 as i64)
            {
                Ok(f) => show(&f),
                Err(_) => format!("={}", b.anchor),
            };
        }
        if let Some(f) = data.formula_shown(r, col, self.id, &doc.range_names()) {
            return show(&f);
        }
        match data.value(r, col) {
            Value::Number(n) => {
                doc.backend
                    .format(&Value::Number(n), "General", doc.date_system())
                    .text
            }
            v => plain_text(&v),
        }
    }

    fn col_width_chars(&self, col: Col) -> f32 {
        let header = self.col_header(col).chars().count();
        let rows = self.shape().rows.min(50);
        let mut w = CellWindow::new(0..rows, col..col + 1);
        self.fetch(0..rows, col..col + 1, &mut w);
        let widest = w
            .cells
            .iter()
            .map(|c| {
                w.text[c.text_start as usize..(c.text_start + c.text_len) as usize]
                    .chars()
                    .count()
            })
            .max()
            .unwrap_or(0);
        (header.max(widest) as f32 + 1.0).clamp(4.0, 60.0)
    }

    fn row_at_fraction(&self, frac: f64) -> u64 {
        let Ok(st) = self.state.read() else { return 0 };
        let rows = st.view_len();
        let frac = frac.clamp(0.0, 1.0);
        let info = st.data.src.info();
        if st.view.is_none() && !info.done && info.progress.total > 0 {
            let byte = (frac * info.progress.total as f64) as u64;
            return st
                .data
                .anchor_to_row(RowAnchor::Byte(byte))
                .min(rows.saturating_sub(1));
        }
        ((frac * rows as f64) as u64).min(rows.saturating_sub(1))
    }
}
