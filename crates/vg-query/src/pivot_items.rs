//! The items of pivot fields: distinct values of a column, or groups of its dates or numbers.
use crate::pivot::bad;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;
use vg_core::{
    item_cmp, item_text, DateSystem, ErrorKind, PivotDateUnit, PivotGroupBy, PivotGroupRange,
    PivotItems, PivotRows, PivotSort, PivotSpec, Raw, Result, Value,
};
use vg_datetime::Civil;

/// Most items a grouped field may have (Excel's limit of items per field).
const MAX_GROUP_ITEMS: f64 = 1_048_576.0;
/// Dates in text remembered with their group, so repeated dates are parsed once.
const MAX_TEXT_DATES: usize = 1 << 18;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum OtherKey {
    Blank,
    Bool(bool),
    Err(ErrorKind),
}

/// The distinct items of one field, numbered as they are first seen.
#[derive(Default)]
pub(crate) struct Interner {
    text: FxHashMap<Box<str>, u32>,
    num: FxHashMap<u64, u32>,
    other: FxHashMap<OtherKey, u32>,
    pub values: Vec<Value>,
    pub hidden: Vec<bool>,
    /// Lower-case display texts of the items a filter hides.
    hide: Option<FxHashSet<String>>,
}

impl Interner {
    /// Leaves out the items displayed as one of `texts`.
    pub fn hide(&mut self, texts: &[String]) {
        self.hide
            .get_or_insert_with(FxHashSet::default)
            .extend(texts.iter().map(|h| h.to_lowercase()));
    }

    fn hides(&self, v: &Value) -> bool {
        self.hide
            .as_ref()
            .is_some_and(|h| h.contains(&item_text(v).to_lowercase()))
    }

    fn push(&mut self, v: Value) -> u32 {
        let id = self.values.len() as u32;
        let hidden = self.hides(&v);
        self.values.push(v);
        self.hidden.push(hidden);
        id
    }

    /// The number of the item of `v`.
    pub fn id(&mut self, v: &Raw<'_>, buf: &mut String) -> u32 {
        match v {
            Raw::Number(x) => {
                let x = if *x == 0.0 { 0.0 } else { *x };
                if let Some(&i) = self.num.get(&x.to_bits()) {
                    return i;
                }
                let i = self.push(Value::Number(x));
                self.num.insert(x.to_bits(), i);
                i
            }
            Raw::Text(t) => {
                let key: &str = if t.bytes().any(|b| b.is_ascii_uppercase() || b >= 0x80) {
                    buf.clear();
                    for c in t.chars() {
                        buf.extend(c.to_lowercase());
                    }
                    buf
                } else {
                    t
                };
                if let Some(&i) = self.text.get(key) {
                    return i;
                }
                let key: Box<str> = key.into();
                let i = self.push(Value::Text(Arc::from(&**t)));
                self.text.insert(key, i);
                i
            }
            Raw::Empty | Raw::Bool(_) | Raw::Error(_) => {
                let (k, val) = match v {
                    Raw::Bool(b) => (OtherKey::Bool(*b), Value::Bool(*b)),
                    Raw::Error(e) => (OtherKey::Err(*e), Value::Error(*e)),
                    _ => (OtherKey::Blank, Value::Empty),
                };
                if let Some(&i) = self.other.get(&k) {
                    return i;
                }
                let i = self.push(val);
                self.other.insert(k, i);
                i
            }
        }
    }
}

/// How a slot turns cells into items.
pub(crate) enum SlotKind {
    Plain,
    Date {
        unit: PivotDateUnit,
        date: DateSystem,
    },
    Number {
        width: f64,
    },
}

/// A field on an axis or filter while the source is read.
pub(crate) struct Slot {
    pub field: u32,
    /// Its column within the source.
    pub col: usize,
    pub kind: SlotKind,
    /// For a grouped field: its [`Column`], by number.
    pub column: usize,
    /// The items so far. For a grouped field they are numbers: the group's place in the list
    /// of groups (0: before the start, `f64::INFINITY`: after the end), or the value itself
    /// when the start is not known yet.
    pub items: Interner,
    start: Option<f64>,
    end: Option<f64>,
}

/// A grouped column while the source is read: the values it has. Of constant size (but for a
/// bounded list of dates in text), whatever the column holds.
pub(crate) struct Column {
    pub col: usize,
    /// It is grouped as dates.
    pub dates: bool,
    /// The value of the row being read (`None`: blank).
    pub now: Option<f64>,
    date: DateSystem,
    min: f64,
    max: f64,
    integers: bool,
    blanks: bool,
    texts: FxHashMap<Box<str>, f64>,
}

impl Column {
    pub fn new(slot: &Slot) -> Column {
        let date = match slot.kind {
            SlotKind::Date { date, .. } => Some(date),
            _ => None,
        };
        Column {
            col: slot.col,
            dates: date.is_some(),
            now: None,
            date: date.unwrap_or_default(),
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            integers: true,
            blanks: false,
            texts: FxHashMap::default(),
        }
    }

    /// Takes in the cell of the next row; `false` when it cannot be grouped.
    pub fn read(&mut self, v: &Raw<'_>, rows: &dyn PivotRows) -> bool {
        self.now = match v {
            Raw::Empty => {
                self.blanks = true;
                None
            }
            Raw::Number(x) if x.is_finite() => Some(*x),
            Raw::Text(t) if self.dates => match self.texts.get(&**t) {
                Some(x) => Some(*x),
                None => {
                    let Some(x) = rows.text_date(t) else {
                        return false;
                    };
                    if self.texts.len() < MAX_TEXT_DATES {
                        self.texts.insert(Box::from(&**t), x);
                    }
                    Some(x)
                }
            },
            _ => return false,
        };
        let Some(x) = self.now else {
            return true;
        };
        if x < self.min || x > self.max {
            if self.dates && vg_datetime::serial_to_civil(x, self.date).is_none() {
                return false;
            }
            self.min = self.min.min(x);
            self.max = self.max.max(x);
        }
        self.integers &= x.fract() == 0.0;
        true
    }
}

/// `(x - start) / width` as a whole number of bins (a value a rounding error below an edge is
/// on it).
fn bin(x: f64, start: f64, width: f64) -> f64 {
    let q = (x - start) / width;
    let r = q.round();
    if (q - r).abs() <= 1e-9 * q.abs().max(1.0) {
        r
    } else {
        q.floor()
    }
}

/// Group `u` of a date within the unit: the year, 1..=4, 1..=12, 1..=366.
fn unit_of(c: Civil, u: PivotDateUnit) -> i32 {
    match u {
        PivotDateUnit::Years => c.y,
        PivotDateUnit::Quarters => i32::from((c.m - 1) / 3 + 1),
        PivotDateUnit::Months => i32::from(c.m),
        PivotDateUnit::Days => {
            const BEFORE: [i32; 12] = [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335];
            BEFORE[usize::from(c.m - 1)] + i32::from(c.d.max(1))
        }
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

impl Slot {
    pub fn new(field: u32, spec: &PivotSpec, date: DateSystem) -> Slot {
        let g = spec.group(field);
        let kind = match g.map(|g| g.by) {
            None => SlotKind::Plain,
            Some(PivotGroupBy::Date(unit)) => SlotKind::Date { unit, date },
            Some(PivotGroupBy::Number(width)) => SlotKind::Number { width },
        };
        Slot {
            field,
            col: spec.source_col(field) as usize,
            kind,
            column: 0,
            items: Interner::default(),
            start: g.and_then(|g| g.start),
            end: g.and_then(|g| g.end),
        }
    }

    /// Numbers whose first bin starts at the smallest of them.
    pub fn waits_for_start(&self) -> bool {
        matches!(self.kind, SlotKind::Number { .. }) && self.start.is_none()
    }

    /// The item of the value `x` of its column (`None`: blank).
    pub fn group_id(&mut self, x: Option<f64>, buf: &mut String) -> u32 {
        let Some(x) = x else {
            return self.items.id(&Raw::Empty, buf);
        };
        let before = self.start.is_some_and(|s| x < s);
        let place = match &self.kind {
            _ if before => 0.0,
            SlotKind::Date { unit, date } => {
                // The end is a day: all of it is included.
                if self.end.is_some_and(|e| x >= e.floor() + 1.0) {
                    f64::INFINITY
                } else {
                    // The column has checked that it is a date.
                    vg_datetime::serial_to_civil(x, *date)
                        .map_or(0.0, |c| f64::from(unit_of(c.0, *unit)))
                }
            }
            SlotKind::Number { width } => match self.start {
                None => x,
                _ if self.end.is_some_and(|e| x > e) => f64::INFINITY,
                Some(s) => bin(x, s, *width) + 1.0,
            },
            SlotKind::Plain => x,
        };
        self.items.id(&Raw::Number(place), buf)
    }
}

/// `list` (items in ascending order) put in the order `sort` asks for: the numbers of the
/// items in `list`.
fn sorted(list: &[Value], sort: &PivotSort) -> Vec<u32> {
    let mut order: Vec<u32> = (0..list.len() as u32).collect();
    match sort {
        PivotSort::Ascending | PivotSort::Value { .. } => {}
        PivotSort::Descending => {
            order.reverse();
            // The blank item stays last.
            order.sort_by_key(|&i| list[i as usize] == Value::Empty);
        }
        PivotSort::Manual(names) => {
            let at: FxHashMap<String, usize> = names
                .iter()
                .enumerate()
                .map(|(i, n)| (n.to_lowercase(), i))
                .collect();
            order.sort_by_key(|&i| {
                at.get(&item_text(&list[i as usize]).to_lowercase())
                    .copied()
                    .unwrap_or(usize::MAX)
            });
        }
    }
    order
}

/// The items of a field that is not grouped, in order, and the place each got there.
pub(crate) fn plain_items(slot: Slot, sort: &PivotSort) -> (PivotItems, Vec<u32>) {
    let it = slot.items;
    let mut asc: Vec<u32> = (0..it.values.len() as u32).collect();
    asc.sort_by(|&a, &b| item_cmp(&it.values[a as usize], &it.values[b as usize]));
    let list: Vec<Value> = asc.iter().map(|&i| it.values[i as usize].clone()).collect();
    let order: Vec<u32> = sorted(&list, sort)
        .into_iter()
        .map(|i| asc[i as usize])
        .collect();
    let mut rank = vec![0u32; order.len()];
    for (new, &old) in order.iter().enumerate() {
        rank[old as usize] = new as u32;
    }
    let items = PivotItems {
        field: slot.field,
        items: order
            .iter()
            .map(|&o| it.values[o as usize].clone())
            .collect(),
        hidden: order.iter().map(|&o| it.hidden[o as usize]).collect(),
        ..Default::default()
    };
    (items, rank)
}

/// A bin edge as Excel writes it: at most 15 significant digits.
fn edge(x: f64) -> String {
    let r: f64 = format!("{x:.14e}").parse().unwrap_or(x);
    item_text(&Value::Number(if r == 0.0 { 0.0 } else { r }))
}

/// `m/d/yyyy`, as in the labels of the dates before and after those grouped.
fn date_label(serial: f64, date: DateSystem) -> String {
    vg_datetime::serial_to_civil(serial, date).map_or_else(
        || item_text(&Value::Number(serial)),
        |(c, _)| format!("{}/{}/{}", c.m, c.d, c.y),
    )
}

/// The items of a grouped field (every group, in order) and the place of each item seen.
pub(crate) fn group_items(
    slot: Slot,
    column: &Column,
    sort: &PivotSort,
    date: DateSystem,
) -> Result<(PivotItems, Vec<u32>)> {
    let seen = column.max >= column.min;
    let (min, max) = if seen {
        (column.min, column.max)
    } else {
        (0.0, 0.0)
    };
    let mut labels: Vec<String> = Vec::new();
    // Where the groups' places (see `Slot::items`) start.
    let mut first = 0.0;
    let mut late: Option<(f64, f64)> = None;
    let range = |start: f64, end: f64| PivotGroupRange {
        start,
        end,
        min,
        max,
        integers: column.integers,
        blanks: column.blanks,
    };
    let info = match &slot.kind {
        SlotKind::Date { unit, .. } => {
            let start = slot.start.unwrap_or(min.floor());
            // The last day grouped.
            let last = slot.end.unwrap_or(max).floor().max(start);
            let end = slot.end.unwrap_or(last + 1.0);
            labels.push(format!("<{}", date_label(start, date)));
            match unit {
                PivotDateUnit::Years => {
                    let year =
                        |s: f64| vg_datetime::serial_to_civil(s, date).map_or(1900, |c| c.0.y);
                    let (a, b) = (year(start), year(last));
                    first = f64::from(a) - 1.0;
                    labels.extend((a..=b).map(|y| y.to_string()));
                }
                PivotDateUnit::Quarters => labels.extend((1..=4).map(|q| format!("Qtr{q}"))),
                PivotDateUnit::Months => labels.extend(MONTHS.map(String::from)),
                PivotDateUnit::Days => {
                    for (m, name) in (1u8..).zip(MONTHS) {
                        // A leap year has them all.
                        let days = vg_datetime::days_in_month(2000, m);
                        labels.extend((1..=days).map(|d| format!("{d}-{name}")));
                    }
                }
            }
            labels.push(format!(">{}", date_label(end, date)));
            range(start, end)
        }
        SlotKind::Number { width } => {
            let start = slot.start.unwrap_or(min);
            let end = slot.end.unwrap_or(max).max(start);
            let n = bin(end, start, *width) + 1.0;
            if n > MAX_GROUP_ITEMS {
                return Err(bad(
                    "the grouping makes too many groups: use a larger interval",
                ));
            }
            if slot.start.is_none() {
                late = Some((start, *width));
            }
            let whole = column.integers && start.fract() == 0.0 && width.fract() == 0.0;
            labels.push(format!("<{}", edge(start)));
            for k in 0..n as u32 {
                let lo = start + f64::from(k) * width;
                let hi = lo + width - f64::from(u8::from(whole));
                labels.push(if whole && *width == 1.0 {
                    edge(lo)
                } else {
                    format!("{}-{}", edge(lo), edge(hi))
                });
            }
            labels.push(format!(">{}", edge(start + n * width)));
            range(start, end)
        }
        SlotKind::Plain => PivotGroupRange::default(),
    };
    let over = labels.len() - 1;
    let mut list: Vec<Value> = labels
        .into_iter()
        .map(|l| Value::Text(Arc::from(l)))
        .collect();
    if column.blanks {
        list.push(Value::Empty);
    }
    let order = sorted(&list, sort);
    let mut place = vec![0u32; list.len()];
    for (new, &old) in order.iter().enumerate() {
        place[old as usize] = new as u32;
    }
    let rank = slot
        .items
        .values
        .iter()
        .map(|v| {
            let i = match (v, late) {
                (Value::Number(x), Some(_)) if slot.end.is_some_and(|e| *x > e) => over,
                (Value::Number(x), Some((start, width))) => (bin(*x, start, width) + 1.0) as usize,
                (Value::Number(x), None) if x.is_infinite() => over,
                (Value::Number(x), None) if *x == 0.0 => 0,
                (Value::Number(x), None) => (*x - first) as usize,
                _ => list.len() - 1,
            };
            place[i.min(list.len() - 1)]
        })
        .collect();
    let items: Vec<Value> = order.iter().map(|&o| list[o as usize].clone()).collect();
    Ok((
        PivotItems {
            field: slot.field,
            hidden: items.iter().map(|v| slot.items.hides(v)).collect(),
            items,
            shared: order,
            group: Some(info),
        },
        rank,
    ))
}
