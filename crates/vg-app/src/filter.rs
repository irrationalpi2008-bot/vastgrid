//! Filter dialog: builds a `vg_core::Pred` from one or two conditions on a column.
use egui::Ui;
use vg_core::{CmpOp, Col, Pred, Value};

/// Condition operators offered by the dialog.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FilterOp {
    Equals,
    NotEquals,
    Greater,
    GreaterEq,
    Less,
    LessEq,
    Contains,
    NotContains,
    BeginsWith,
    Wildcard,
    IsBlank,
    NotBlank,
    TopN,
    BottomN,
}

impl FilterOp {
    pub const ALL: [FilterOp; 14] = [
        FilterOp::Equals,
        FilterOp::NotEquals,
        FilterOp::Greater,
        FilterOp::GreaterEq,
        FilterOp::Less,
        FilterOp::LessEq,
        FilterOp::Contains,
        FilterOp::NotContains,
        FilterOp::BeginsWith,
        FilterOp::Wildcard,
        FilterOp::IsBlank,
        FilterOp::NotBlank,
        FilterOp::TopN,
        FilterOp::BottomN,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FilterOp::Equals => "equals",
            FilterOp::NotEquals => "does not equal",
            FilterOp::Greater => "is greater than",
            FilterOp::GreaterEq => "is greater than or equal to",
            FilterOp::Less => "is less than",
            FilterOp::LessEq => "is less than or equal to",
            FilterOp::Contains => "contains",
            FilterOp::NotContains => "does not contain",
            FilterOp::BeginsWith => "begins with",
            FilterOp::Wildcard => "matches (? and * wildcards)",
            FilterOp::IsBlank => "is blank",
            FilterOp::NotBlank => "is not blank",
            FilterOp::TopN => "is in the top N",
            FilterOp::BottomN => "is in the bottom N",
        }
    }

    /// Whether the operator takes a value.
    pub fn needs_value(self) -> bool {
        !matches!(self, FilterOp::IsBlank | FilterOp::NotBlank)
    }
}

/// Typed filter value: numbers compare numerically, anything else as text.
fn typed(v: &str) -> Value {
    let t = v.trim();
    match t.parse::<f64>() {
        Ok(n) if n.is_finite() => Value::Number(n),
        _ => Value::Text(v.into()),
    }
}

/// Builds the predicate for one condition.
pub fn condition(col: Col, op: FilterOp, value: &str) -> Result<Pred, String> {
    if op.needs_value() && value.is_empty() {
        return Err("Enter a value to filter by.".into());
    }
    Ok(match op {
        FilterOp::Equals => Pred::Cmp(col, CmpOp::Eq, typed(value)),
        FilterOp::NotEquals => Pred::Cmp(col, CmpOp::Ne, typed(value)),
        FilterOp::Greater => Pred::Cmp(col, CmpOp::Gt, typed(value)),
        FilterOp::GreaterEq => Pred::Cmp(col, CmpOp::Ge, typed(value)),
        FilterOp::Less => Pred::Cmp(col, CmpOp::Lt, typed(value)),
        FilterOp::LessEq => Pred::Cmp(col, CmpOp::Le, typed(value)),
        FilterOp::Contains => Pred::Contains {
            col,
            needle: value.into(),
            case_sensitive: false,
        },
        FilterOp::NotContains => Pred::Not(Box::new(Pred::Contains {
            col,
            needle: value.into(),
            case_sensitive: false,
        })),
        FilterOp::BeginsWith => Pred::StartsWith(col, value.into()),
        FilterOp::Wildcard => Pred::Wildcard(col, value.into()),
        FilterOp::IsBlank => Pred::Blank(col, true),
        FilterOp::NotBlank => Pred::Blank(col, false),
        FilterOp::TopN | FilterOp::BottomN => {
            let n = value
                .trim()
                .parse::<u64>()
                .map_err(|_| "N must be a whole number.".to_string())?;
            Pred::TopN {
                col,
                n,
                largest: op == FilterOp::TopN,
            }
        }
    })
}

/// How two conditions combine.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Combine {
    And,
    Or,
}

/// State of the filter dialog for one column.
#[derive(Clone, Debug, PartialEq)]
pub struct FilterDialog {
    pub col: Col,
    pub col_name: String,
    pub op: FilterOp,
    pub value: String,
    pub second: Option<(Combine, FilterOp, String)>,
    pub error: Option<String>,
}

/// What the user did with the dialog this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum FilterOutcome {
    Open,
    Apply(Pred),
    Cancel,
}

impl FilterDialog {
    pub fn new(col: Col, col_name: String) -> Self {
        FilterDialog {
            col,
            col_name,
            op: FilterOp::Contains,
            value: String::new(),
            second: None,
            error: None,
        }
    }

    /// The predicate for the current fields.
    pub fn build(&self) -> Result<Pred, String> {
        let first = condition(self.col, self.op, &self.value)?;
        match &self.second {
            None => Ok(first),
            Some((comb, op, v)) => {
                let second = condition(self.col, *op, v)?;
                Ok(match comb {
                    Combine::And => Pred::And(vec![first, second]),
                    Combine::Or => Pred::Or(vec![first, second]),
                })
            }
        }
    }

    fn op_row(ui: &mut Ui, id: &str, op: &mut FilterOp, value: &mut String) -> bool {
        let mut enter = false;
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt(id)
                .width(190.0)
                .selected_text(op.label())
                .show_ui(ui, |ui| {
                    for o in FilterOp::ALL {
                        ui.selectable_value(op, o, o.label());
                    }
                });
            if op.needs_value() {
                let r = ui.add(
                    egui::TextEdit::singleline(value)
                        .desired_width(160.0)
                        .hint_text("value"),
                );
                enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            }
        });
        enter
    }

    /// Draws the dialog contents.
    pub fn ui(&mut self, ui: &mut Ui) -> FilterOutcome {
        ui.label(format!("Show rows where {} …", self.col_name));
        ui.add_space(4.0);
        let mut enter = Self::op_row(ui, "filter-op-1", &mut self.op, &mut self.value);
        match &mut self.second {
            Some((comb, op, v)) => {
                ui.horizontal(|ui| {
                    ui.radio_value(comb, Combine::And, "And");
                    ui.radio_value(comb, Combine::Or, "Or");
                });
                enter |= Self::op_row(ui, "filter-op-2", op, v);
                if ui.small_button("Remove condition").clicked() {
                    self.second = None;
                }
            }
            None => {
                if ui.small_button("Add condition").clicked() {
                    self.second = Some((Combine::And, FilterOp::Contains, String::new()));
                }
            }
        }
        if let Some(e) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        ui.add_space(6.0);
        let mut out = FilterOutcome::Open;
        ui.horizontal(|ui| {
            if ui.button("Apply").clicked() || enter {
                match self.build() {
                    Ok(p) => out = FilterOutcome::Apply(p),
                    Err(e) => self.error = Some(e),
                }
            }
            if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                out = FilterOutcome::Cancel;
            }
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_predicates() {
        assert_eq!(
            condition(2, FilterOp::Greater, " 5 "),
            Ok(Pred::Cmp(2, CmpOp::Gt, Value::Number(5.0)))
        );
        assert_eq!(
            condition(2, FilterOp::Equals, "abc"),
            Ok(Pred::Cmp(2, CmpOp::Eq, Value::Text("abc".into())))
        );
        assert_eq!(
            condition(1, FilterOp::IsBlank, ""),
            Ok(Pred::Blank(1, true))
        );
        assert!(condition(1, FilterOp::Contains, "").is_err());
        assert!(condition(1, FilterOp::TopN, "x").is_err());
        assert_eq!(
            condition(1, FilterOp::BottomN, "3"),
            Ok(Pred::TopN {
                col: 1,
                n: 3,
                largest: false
            })
        );
        assert!(matches!(
            condition(0, FilterOp::NotContains, "a"),
            Ok(Pred::Not(_))
        ));
        let mut d = FilterDialog::new(0, "Col1".into());
        d.op = FilterOp::GreaterEq;
        d.value = "1".into();
        d.second = Some((Combine::Or, FilterOp::Wildcard, "a*".into()));
        assert_eq!(
            d.build(),
            Ok(Pred::Or(vec![
                Pred::Cmp(0, CmpOp::Ge, Value::Number(1.0)),
                Pred::Wildcard(0, "a*".into())
            ]))
        );
        for op in FilterOp::ALL {
            assert!(!op.label().is_empty());
        }
    }
}
