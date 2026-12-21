//! Column statistics side panel: counts, min/max/mean/stddev, quantiles, top values and a
//! histogram painted natively from `vg_core::ColumnStats`.
use crate::fmt::{group_digits, short_number};
use egui::{pos2, vec2, Color32, Rect, Sense, Ui};
use vg_core::{ColType, ColumnStats, Value};

fn value_text(v: &Option<Value>) -> String {
    match v {
        None => "—".into(),
        Some(Value::Number(n)) => short_number(*n),
        Some(Value::Text(t)) => t.to_string(),
        Some(Value::Bool(b)) => if *b { "TRUE" } else { "FALSE" }.into(),
        Some(Value::Error(e)) => e.as_str().into(),
        Some(Value::Empty) => "(blank)".into(),
        Some(Value::Array(_)) => "{array}".into(),
    }
}

fn type_name(t: ColType) -> &'static str {
    match t {
        ColType::Empty => "Empty",
        ColType::Text => "Text",
        ColType::Number => "Number",
        ColType::Date => "Date",
        ColType::Bool => "Boolean",
        ColType::Mixed => "Mixed",
    }
}

/// Rows of (label, value) shown in the summary table.
pub fn summary_rows(s: &ColumnStats) -> Vec<(&'static str, String)> {
    let mut rows = vec![
        ("Type", type_name(s.inferred).to_string()),
        ("Rows", group_digits(s.count)),
        ("Blank", group_digits(s.blanks)),
        ("Numbers", group_digits(s.numeric)),
        ("Text", group_digits(s.text)),
    ];
    if s.bools > 0 {
        rows.push(("Booleans", group_digits(s.bools)));
    }
    if s.errors > 0 {
        rows.push(("Errors", group_digits(s.errors)));
    }
    let approx = if s.distinct_exact { "" } else { "≈ " };
    rows.push(("Distinct", format!("{approx}{}", group_digits(s.distinct))));
    rows.push(("Min", value_text(&s.min)));
    rows.push(("Max", value_text(&s.max)));
    if let Some(m) = s.mean {
        rows.push(("Mean", short_number(m)));
        rows.push(("Sum", short_number(s.sum)));
    }
    if let Some(sd) = s.stddev {
        rows.push(("Std dev", short_number(sd)));
    }
    if s.max_len > 0 {
        rows.push(("Length", format!("{} – {}", s.min_len, s.max_len)));
    }
    rows
}

/// Draws the statistics for `col_name`.
pub fn show(ui: &mut Ui, col_name: &str, stats: Option<&ColumnStats>, accent: Color32) {
    ui.heading(col_name);
    let Some(s) = stats else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Computing statistics…");
        });
        return;
    };
    if s.partial {
        ui.weak("Sampled from a large column; values are approximate.");
    }
    ui.add_space(4.0);
    egui::Grid::new("stats-grid")
        .num_columns(2)
        .striped(true)
        .spacing(vec2(16.0, 4.0))
        .show(ui, |ui| {
            for (k, v) in summary_rows(s) {
                ui.weak(k);
                ui.label(v);
                ui.end_row();
            }
        });
    if let Some(q) = s.quantiles {
        ui.add_space(8.0);
        ui.strong("Quantiles");
        egui::Grid::new("stats-quantiles")
            .num_columns(2)
            .spacing(vec2(16.0, 2.0))
            .show(ui, |ui| {
                for (k, v) in ["Min", "25%", "Median", "75%", "Max"].iter().zip(q) {
                    ui.weak(*k);
                    ui.label(short_number(v));
                    ui.end_row();
                }
            });
    }
    if !s.hist.is_empty() {
        ui.add_space(8.0);
        ui.strong("Distribution");
        let max = s.hist.iter().map(|b| b.count).max().unwrap_or(0).max(1);
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 90.0), Sense::hover());
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
        let n = s.hist.len() as f32;
        let bw = rect.width() / n;
        let mut hovered = None;
        for (i, b) in s.hist.iter().enumerate() {
            let h = (b.count as f32 / max as f32) * (rect.height() - 6.0);
            let x0 = rect.min.x + i as f32 * bw;
            let bar = Rect::from_min_max(
                pos2(x0 + 1.0, rect.max.y - h - 2.0),
                pos2(x0 + bw - 1.0, rect.max.y - 2.0),
            );
            let col_rect = Rect::from_min_max(pos2(x0, rect.min.y), pos2(x0 + bw, rect.max.y));
            let hot = resp.hover_pos().is_some_and(|p| col_rect.contains(p));
            if hot {
                hovered = Some(b);
            }
            p.rect_filled(
                bar,
                1.0,
                if hot {
                    accent
                } else {
                    accent.gamma_multiply(0.7)
                },
            );
        }
        if let Some(b) = hovered {
            resp.on_hover_text(format!(
                "{} – {}: {}",
                short_number(b.lo),
                short_number(b.hi),
                group_digits(b.count)
            ));
        }
    }
    if !s.top.is_empty() {
        ui.add_space(8.0);
        ui.strong("Most frequent");
        let max = s.top.iter().map(|t| t.1).max().unwrap_or(1).max(1);
        for (v, c) in &s.top {
            let (rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
            let frac = *c as f32 / max as f32;
            ui.painter().rect_filled(
                Rect::from_min_size(rect.min, vec2(rect.width() * frac, rect.height())),
                2.0,
                accent.gamma_multiply(0.18),
            );
            let text = if v.is_empty() { "(blank)" } else { v.as_str() };
            ui.painter().text(
                rect.left_center() + vec2(4.0, 0.0),
                egui::Align2::LEFT_CENTER,
                text,
                egui::FontId::proportional(12.0),
                ui.visuals().text_color(),
            );
            ui.painter().text(
                rect.right_center() - vec2(4.0, 0.0),
                egui::Align2::RIGHT_CENTER,
                group_digits(*c),
                egui::FontId::proportional(12.0),
                ui.visuals().weak_text_color(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_cover_numbers_and_text() {
        let s = ColumnStats {
            inferred: ColType::Number,
            count: 1000,
            numeric: 990,
            blanks: 10,
            distinct: 990,
            distinct_exact: false,
            min: Some(Value::Number(1.0)),
            max: Some(Value::Number(990.0)),
            mean: Some(495.5),
            stddev: Some(285.9),
            sum: 490_545.0,
            ..ColumnStats::default()
        };
        let rows = summary_rows(&s);
        assert!(rows.contains(&("Distinct", "≈ 990".to_string())));
        assert!(rows.contains(&("Mean", "495.5".to_string())));
        assert!(rows.contains(&("Max", "990".to_string())));
        let t = ColumnStats {
            min: Some(Value::Text("apple".into())),
            ..ColumnStats::default()
        };
        assert!(summary_rows(&t).contains(&("Min", "apple".to_string())));
        assert_eq!(value_text(&None), "—");
    }
}
