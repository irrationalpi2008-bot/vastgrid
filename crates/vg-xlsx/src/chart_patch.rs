//! Applying the edits of a file's chart to its part ([`patch_chart`]): only what the model
//! says changed is rewritten, everything else keeps its bytes (formatting, data labels,
//! extensions and whatever else the model does not know).
//!
//! The change is made in steps, each against the part the step before it left: series removed,
//! the chart type, sources (and series added), titles, the legend.
use crate::chart::{
    auto_fill, axes_xml, axis_pos, cross_between, data_tags, data_xml, group_close, group_open,
    grouping_val, legend_val, legend_xml, ser_xml, series_style, slices, source_text, title_body,
    title_xml, tx_xml, AXES, NS_A,
};
use crate::chart_model::{kind_of, parse_chart, Layout, Theme};
use crate::xmltree::{Edits, El, Tree};
use rustc_hash::FxHashMap;
use vg_core::{Chart, ChartGrouping, ChartKind, ChartSource, SeriesFill};

/// Children of `<c:chart>`, in schema order.
const CHART: [&str; 13] = [
    "title",
    "autoTitleDeleted",
    "pivotFmts",
    "view3D",
    "floor",
    "sideWall",
    "backWall",
    "plotArea",
    "legend",
    "plotVisOnly",
    "dispBlanksAs",
    "showDLblsOverMax",
    "extLst",
];
/// Children of a plot group up to its axis ids.
const GROUP: [&str; 20] = [
    "barDir",
    "wireframe",
    "scatterStyle",
    "radarStyle",
    "ofPieType",
    "grouping",
    "varyColors",
    "ser",
    "dLbls",
    "gapWidth",
    "overlap",
    "serLines",
    "dropLines",
    "hiLowLines",
    "upDownBars",
    "marker",
    "smooth",
    "firstSliceAng",
    "holeSize",
    "axId",
];
const CAT_AX: [&str; 21] = [
    "axId",
    "scaling",
    "delete",
    "axPos",
    "majorGridlines",
    "minorGridlines",
    "title",
    "numFmt",
    "majorTickMark",
    "minorTickMark",
    "tickLblPos",
    "spPr",
    "txPr",
    "crossAx",
    "crosses",
    "crossesAt",
    "auto",
    "lblAlgn",
    "lblOffset",
    "noMultiLvlLbl",
    "extLst",
];
const VAL_AX: [&str; 21] = [
    "axId",
    "scaling",
    "delete",
    "axPos",
    "majorGridlines",
    "minorGridlines",
    "title",
    "numFmt",
    "majorTickMark",
    "minorTickMark",
    "tickLblPos",
    "spPr",
    "txPr",
    "crossAx",
    "crosses",
    "crossesAt",
    "crossBetween",
    "majorUnit",
    "minorUnit",
    "dispUnits",
    "extLst",
];
const LEGEND: [&str; 6] = [
    "legendPos",
    "legendEntry",
    "layout",
    "overlay",
    "spPr",
    "txPr",
];

/// Children of `<c:ser>` a chart of `kind` may have, in schema order.
fn ser_order(kind: ChartKind) -> &'static [&'static str] {
    match kind {
        ChartKind::Column | ChartKind::Bar | ChartKind::Other => &[
            "idx",
            "order",
            "tx",
            "spPr",
            "invertIfNegative",
            "pictureOptions",
            "dPt",
            "dLbls",
            "trendline",
            "errBars",
            "cat",
            "val",
            "shape",
            "extLst",
        ],
        ChartKind::Line => &[
            "idx",
            "order",
            "tx",
            "spPr",
            "marker",
            "dPt",
            "dLbls",
            "trendline",
            "errBars",
            "cat",
            "val",
            "smooth",
            "extLst",
        ],
        ChartKind::Area => &[
            "idx",
            "order",
            "tx",
            "spPr",
            "pictureOptions",
            "dPt",
            "dLbls",
            "trendline",
            "errBars",
            "cat",
            "val",
            "extLst",
        ],
        ChartKind::Pie => &[
            "idx",
            "order",
            "tx",
            "spPr",
            "explosion",
            "dPt",
            "dLbls",
            "cat",
            "val",
            "extLst",
        ],
        ChartKind::Scatter => &[
            "idx",
            "order",
            "tx",
            "spPr",
            "marker",
            "dPt",
            "dLbls",
            "trendline",
            "errBars",
            "xVal",
            "yVal",
            "smooth",
            "extLst",
        ],
    }
}

/// `new` written into the chart part `xml`. `None` when a step left something that is not a
/// chart part (a bug: the caller reports the chart as not saved rather than write it).
pub(crate) fn patch_chart(xml: &[u8], new: &Chart, theme: &Theme) -> Option<Vec<u8>> {
    let mut xml = xml.to_vec();
    // Generated elements are written with the prefixes `c:` and `a:`; `Out` maps them to the
    // part's own, which has to declare DrawingML's.
    if let Some(x) = declare_drawing_ns(&xml)? {
        xml = x;
    }
    // Bars that turn take the titles of their axes with them.
    let first = Chart::group(&parse_chart(&xml, new.anchor, theme)?, 0).kind;
    let turned = (first == ChartKind::Bar) != (new.kind == ChartKind::Bar);
    let turn = if turned {
        turn_titles
    } else {
        |_: &mut Patch<'_>| {}
    };
    for step in [remove_series, change_type, turn, sources, titles, legend] {
        let t = Tree::parse(&xml)?;
        let l = Layout::of(&t)?;
        let cur = parse_chart(&xml, new.anchor, theme)?;
        let mut p = Patch {
            pre: prefixes(&t),
            t: &t,
            l: &l,
            cur: &cur,
            new,
            ed: Edits::default(),
        };
        step(&mut p);
        if !p.ed.is_empty() {
            let ed = p.ed;
            xml = ed.apply(&xml);
        }
    }
    parse_chart(&xml, new.anchor, theme)?;
    Some(xml)
}

/// The prefixes the part binds to the chart and DrawingML namespaces, with their colons.
fn prefixes(t: &Tree<'_>) -> (String, String) {
    let a = crate::chart::prefix_for(t.start_tag(Tree::ROOT), NS_A);
    (
        t.prefix(Tree::ROOT).to_string(),
        a.unwrap_or_else(|| "a:".into()),
    )
}

/// The part with DrawingML's namespace declared on its root; `Some(None)` when it is.
fn declare_drawing_ns(xml: &[u8]) -> Option<Option<Vec<u8>>> {
    let t = Tree::parse(xml)?;
    let tag = t.start_tag(Tree::ROOT);
    if crate::chart::prefix_for(tag, NS_A).is_some() {
        return Some(None);
    }
    let mut ed = Edits::default();
    let at = t.span(Tree::ROOT).start + tag.len() - if tag.ends_with(b"/>") { 2 } else { 1 };
    ed.replace(at..at, format!(" xmlns:a=\"{NS_A}\""));
    Some(Some(ed.apply(xml)))
}

struct Patch<'a> {
    t: &'a Tree<'a>,
    l: &'a Layout,
    /// The model of the part as it is.
    cur: &'a Chart,
    new: &'a Chart,
    ed: Edits,
    pre: (String, String),
}

/// Whether two sources read the same thing (their caches aside, unless that is all there is).
fn same(a: &Option<ChartSource>, b: &Option<ChartSource>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.formula == b.formula && (a.formula.is_some() || a.cache == b.cache),
        _ => false,
    }
}

fn is_bar(k: ChartKind) -> bool {
    matches!(k, ChartKind::Column | ChartKind::Bar)
}

/// Element `e` with every element called `name` inside it cut out.
fn without(t: &Tree<'_>, e: El, name: &str) -> String {
    let base = t.span(e).start;
    let raw = t.raw(e);
    let mut out = Vec::with_capacity(raw.len());
    let mut at = 0;
    for d in t.descendants(e).filter(|d| t.name(*d) == name.as_bytes()) {
        let s = t.span(d);
        out.extend_from_slice(&raw[at..s.start - base]);
        at = s.end - base;
    }
    out.extend_from_slice(&raw[at..]);
    String::from_utf8_lossy(&out).into_owned()
}

impl Patch<'_> {
    /// Generated XML with the part's own prefixes (text in it has its `<` escaped).
    fn own(&self, xml: &str) -> String {
        let (c, a) = (self.pre.0.as_str(), self.pre.1.as_str());
        let mut s = xml.to_string();
        if c != "c:" {
            s = s
                .replace("<c:", &format!("<{c}"))
                .replace("</c:", &format!("</{c}"));
        }
        if a != "a:" {
            s = s
                .replace("<a:", &format!("<{a}"))
                .replace("</a:", &format!("</{a}"));
        }
        s
    }

    fn raw(&self, e: El) -> String {
        String::from_utf8_lossy(self.t.raw(e)).into_owned()
    }

    fn insert(&mut self, parent: El, order: &[&str], name: &str, xml: &str) {
        let xml = self.own(xml);
        self.ed.insert(self.t, parent, order, name, &xml);
    }

    /// Sets `<c:name val="..."/>` in `parent`.
    fn set(&mut self, parent: El, order: &[&str], name: &str, val: &str) {
        match self.t.child(parent, name) {
            Some(e) if self.t.attr(e, "val").as_deref() == Some(val) => {}
            Some(e) => self.ed.set_val(self.t, e, val),
            None => self.insert(parent, order, name, &format!("<c:{name} val=\"{val}\"/>")),
        }
    }

    /// Sets the title of `parent` (the chart, or an axis whose title is read `upright`).
    fn set_title(
        &mut self,
        parent: El,
        order: &[&str],
        cur: &Option<ChartSource>,
        new: &Option<ChartSource>,
        upright: bool,
    ) {
        if same(cur, new) {
            return;
        }
        let t = self.t;
        let el = t.child(parent, "title");
        let (Some(n), Some(e)) = (new, el) else {
            match (new, el) {
                (Some(n), None) => {
                    let x = title_xml(n, upright);
                    self.insert(parent, order, "title", &x);
                }
                (None, Some(e)) => self.ed.remove(t, e),
                _ => {}
            }
            return;
        };
        let tx = t.child(e, "tx");
        if let (Some(tx), None) = (tx, &n.formula) {
            // Text for text: the first run takes it, with its formatting.
            let runs = t.child(tx, "rich").map(|r| {
                t.descendants(r)
                    .filter(|x| matches!(t.name(*x), b"r" | b"fld" | b"br"))
                    .collect::<Vec<_>>()
            });
            let first = runs
                .as_ref()
                .and_then(|r| r.iter().copied().find(|x| t.name(*x) == b"r"))
                .and_then(|r| Some((r, t.child(r, "t")?)));
            if let (Some(runs), Some((r, text))) = (runs, first) {
                self.ed
                    .set_text(t, text, &source_text(n).unwrap_or_default());
                // The other runs go, and the paragraphs that held only them.
                let rich = t.child(tx, "rich").unwrap_or(tx);
                for p in t.children(rich).filter(|p| t.name(*p) == b"p") {
                    let s = t.span(p);
                    if !s.contains(&t.span(r).start) {
                        self.ed.remove(t, p);
                        continue;
                    }
                    for o in &runs {
                        if *o != r && s.contains(&t.span(*o).start) {
                            self.ed.remove(t, *o);
                        }
                    }
                }
                return;
            }
        }
        if tx.is_some_and(|tx| self.set_formula(tx, n)) {
            return;
        }
        let x = tx_xml(n, Some(title_body(upright)));
        match tx {
            Some(tx) => {
                let x = self.own(&x);
                self.ed.replace(t.span(tx), x);
            }
            None => self.insert(e, &["tx", "layout", "overlay"], "tx", &x),
        }
    }

    /// Points the reference in `e` (`<c:val>`, `<c:tx>` ...) at `new`'s formula. False when
    /// `e` does not hold one that can be changed in place.
    fn set_formula(&mut self, e: El, new: &ChartSource) -> bool {
        let t = self.t;
        let Some(f) = &new.formula else { return false };
        let Some(r) = t.children(e).find(|c| t.child(*c, "f").is_some()) else {
            return false;
        };
        let keep_cache = !new.edited;
        // It comes with a text of its own: written anew.
        if !keep_cache && !new.cache.is_empty() {
            return false;
        }
        if !keep_cache && t.name(r) == b"multiLvlStrRef" {
            return false;
        }
        for c in t.children(r) {
            match t.name(c) {
                b"f" => self.ed.set_text(t, c, f),
                b"numCache" | b"strCache" | b"multiLvlStrCache" if !keep_cache => {
                    self.ed.remove(t, c)
                }
                _ => {}
            }
        }
        true
    }

    /// The axes the first group is plotted on.
    fn first_axes(&self) -> (Option<El>, Option<El>) {
        self.l.axes_of(self.t, 0)
    }
}

/// Rewrites which legend entries the legend's `<c:legendEntry>`s are about: `to` gives an
/// entry's new number, `None` when it is gone.
fn legend_entries(p: &mut Patch<'_>, to: impl Fn(usize) -> Option<usize>) {
    let t = p.t;
    let Some(l) = t.child(p.l.chart, "legend") else {
        return;
    };
    for e in t.children(l).filter(|e| t.name(*e) == b"legendEntry") {
        let Some(i) = t.child(e, "idx") else { continue };
        let old = t.attr(i, "val").and_then(|v| v.trim().parse().ok());
        match old.and_then(&to) {
            None => p.ed.remove(t, e),
            now if now != old => p.ed.set_val(t, i, &now.unwrap_or(0).to_string()),
            _ => {}
        }
    }
}

/// Turns the titles of the first group's axes to run along them.
fn turn_titles(p: &mut Patch<'_>) {
    let t = p.t;
    let bar = p.new.kind == ChartKind::Bar;
    let (cat, val) = p.first_axes();
    for (axis, upright) in [(cat, bar), (val, !bar)] {
        let Some(title) = axis.and_then(|a| t.child(a, "title")) else {
            continue;
        };
        for body in [["tx", "rich", "bodyPr"].as_slice(), &["txPr", "bodyPr"]] {
            let Some(b) = t.path(title, body) else {
                continue;
            };
            let rot = t.attr(b, "rot");
            let level = matches!(rot.as_deref(), None | Some("0"));
            let to = match (upright, level) {
                (true, true) => "-5400000",
                (false, false) => "0",
                _ => continue,
            };
            let at = t.span(b).start;
            let tag = String::from_utf8_lossy(t.start_tag(b)).into_owned();
            let new = match tag.find(" rot=").and_then(|i| {
                let quote = tag[i + 5..].chars().next()?;
                Some((i, i + 7 + tag[i + 6..].find(quote)?))
            }) {
                Some((i, j)) => format!("{} rot=\"{to}\"{}", &tag[..i], &tag[j..]),
                None => {
                    let i = tag
                        .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
                        .unwrap_or(tag.len());
                    format!("{} rot=\"{to}\"{}", &tag[..i], &tag[i..])
                }
            };
            p.ed.replace(at..at + tag.len(), new);
        }
    }
}

/// Removes the series the model no longer has, with the plot groups and axes only they used.
fn remove_series(p: &mut Patch<'_>) {
    let (t, l) = (p.t, p.l);
    let keep: Vec<bool> = (0..l.series.len() as u32)
        .map(|k| p.new.series.iter().any(|s| s.file_id == Some(k)))
        .collect();
    if keep.iter().all(|k| *k) {
        return;
    }
    // The entries of a pie chart are its slices.
    if p.cur.kind != ChartKind::Pie {
        legend_entries(p, |i| match keep.get(i) {
            Some(true) => Some(keep[..i].iter().filter(|k| **k).count()),
            Some(false) => None,
            None => Some(i - keep.iter().filter(|k| !**k).count()),
        });
    }
    // Every series of the part replaced by new ones: the first group stays to hold them.
    let mut alive: Vec<usize> = (0..l.groups.len())
        .filter(|&g| {
            let mut own = l.series.iter().zip(&keep).filter(|((x, _), _)| *x == g);
            own.clone().next().is_none() || own.any(|(_, k)| *k)
        })
        .collect();
    if !keep.iter().any(|k| *k) {
        alive = vec![0];
    }
    for (&(g, s), k) in l.series.iter().zip(&keep) {
        if !k && alive.contains(&g) {
            p.ed.remove(t, s);
        }
    }
    if alive.len() == l.groups.len() {
        return;
    }
    let used: Vec<String> = alive.iter().flat_map(|&g| l.axis_ids(t, g)).collect();
    for (g, &e) in l.groups.iter().enumerate() {
        if !alive.contains(&g) {
            p.ed.remove(t, e);
        }
    }
    for &a in &l.axes {
        if !t.val(a, "axId").is_some_and(|id| used.contains(&id)) {
            p.ed.remove(t, a);
        }
    }
    // The secondary axes became the only ones: shown, and crossing where primary axes do.
    if let Some(&g) = alive.first().filter(|&&g| l.secondary(t, g)) {
        let (cat, val) = l.axes_of(t, g);
        let pos = axis_pos(kind_of(t, l.groups[g]));
        for (a, order, pos) in [(cat, &CAT_AX, pos.0), (val, &VAL_AX, pos.1)] {
            let Some(a) = a else { continue };
            p.set(a, order, "delete", "0");
            p.set(a, order, "axPos", pos);
            match t.child(a, "crossesAt") {
                Some(_) => {}
                None => p.set(a, order, "crosses", "autoZero"),
            }
        }
    }
}

/// Changes the type of the chart (which joins the groups of a combination chart) or how its
/// series are stacked.
fn change_type(p: &mut Patch<'_>) {
    let (t, l, cur, new) = (p.t, p.l, p.cur, p.new);
    if (cur.kind, cur.grouping, &cur.more) == (new.kind, new.grouping, &new.more)
        || !new.more.is_empty()
        || new.kind == ChartKind::Other
    {
        return;
    }
    let Some(&first) = l.groups.first() else {
        return;
    };
    // Entries for series and entries for slices are not about the same things.
    if (cur.kind == ChartKind::Pie) != (new.kind == ChartKind::Pie) {
        legend_entries(p, |_| None);
    }
    let stacking = cur.grouping != new.grouping;
    if l.groups.len() == 1 && (cur.kind == new.kind || is_bar(cur.kind) && is_bar(new.kind)) {
        // The same element with other settings.
        if is_bar(new.kind) {
            let dir = if new.kind == ChartKind::Bar {
                "bar"
            } else {
                "col"
            };
            p.set(first, &GROUP, "barDir", dir);
            if cur.kind != new.kind {
                swap_axes(p);
            }
        }
        if stacking {
            p.set(
                first,
                &GROUP,
                "grouping",
                grouping_val(new.kind, new.grouping),
            );
            if is_bar(new.kind) && t.name(first) == b"barChart" {
                match (new.grouping, t.child(first, "overlap")) {
                    (ChartGrouping::Standard, Some(o)) => p.ed.remove(t, o),
                    (ChartGrouping::Standard, None) => {}
                    _ => p.set(first, &GROUP, "overlap", "100"),
                }
            }
            // Label positions and trend lines not every stacking has make a file unreadable.
            for d in t.descendants(first) {
                let bad = match t.name(d) {
                    b"dLblPos" => true,
                    b"trendline" => new.grouping != ChartGrouping::Standard,
                    _ => false,
                };
                if bad {
                    p.ed.remove(t, d);
                }
            }
        }
        return;
    }
    let (cat, val) = p.first_axes();
    let id = |a: Option<El>| a.and_then(|a| t.val(a, "axId"));
    let (cat_id, val_id) = match (id(cat), id(val)) {
        (Some(c), Some(v)) => (c, v),
        _ => (AXES.0.to_string(), AXES.1.to_string()),
    };
    let ids = (cat_id.as_str(), val_id.as_str());
    let mut g = p.own(&group_open(new.kind, new.grouping));
    for (k, &(from, s)) in l.series.iter().enumerate() {
        g.push_str(&converted(p, l.groups[from], s, k));
    }
    if let Some(d) = t.child(first, "dLbls").filter(|_| l.groups.len() == 1) {
        g.push_str(&without(t, d, "dLblPos"));
    }
    g.push_str(&p.own(&group_close(new.kind, new.grouping, ids)));
    let have_axes = cat.is_some() && val.is_some();
    if new.kind != ChartKind::Pie && !have_axes {
        g.push_str(&p.own(&axes_xml(new.kind, ids, None, None)));
    }
    p.ed.replace(t.span(first), g);
    for &o in &l.groups[1..] {
        p.ed.remove(t, o);
    }
    for &a in &l.axes {
        let kept = have_axes && new.kind != ChartKind::Pie && (Some(a) == cat || Some(a) == val);
        if !kept {
            p.ed.remove(t, a);
            continue;
        }
        let x = converted_axis(p, a, Some(a) == cat);
        if x.as_bytes() != t.raw(a) {
            p.ed.replace(t.span(a), x);
        }
    }
    // A 3-D chart becomes a flat one.
    if t.name(first).windows(2).any(|w| w == b"3D") || t.name(first) == b"surfaceChart" {
        for n in ["view3D", "floor", "sideWall", "backWall"] {
            if let Some(e) = t.child(l.chart, n) {
                p.ed.remove(t, e);
            }
        }
    }
}

/// Column to bar or back: the axes trade places.
fn swap_axes(p: &mut Patch<'_>) {
    let (cat, val) = p.first_axes();
    let pos = axis_pos(p.new.kind);
    if let Some(a) = cat {
        p.set(a, &CAT_AX, "axPos", pos.0);
    }
    if let Some(a) = val {
        p.set(a, &VAL_AX, "axPos", pos.1);
    }
}

/// Series `s` (the chart's `k`th) of plot group `group` as a series of the new type.
fn converted(p: &Patch<'_>, group: El, s: El, k: usize) -> String {
    let t = p.t;
    let (from, to) = (kind_of(t, group), p.new.kind);
    let alike = from == to || is_bar(from) && is_bar(to);
    // Fills stay fills (bars, areas); lines, markers and slices are styled otherwise.
    let same_style =
        alike || (is_bar(from) || from == ChartKind::Area) && (is_bar(to) || to == ChartKind::Area);
    let restacked = p.cur.grouping != p.new.grouping || p.l.groups.len() > 1;
    let model = p.cur.series.get(k);
    // The colour as the file has it (it may name the theme), else the one it is drawn with.
    let fill = own_fill(t, s, from).unwrap_or_else(|| {
        let (f, n) = model.map_or((SeriesFill::Auto, k), |m| (m.fill, m.color_no.into()));
        p.own(&match f {
            SeriesFill::Rgb(_) => crate::chart::fill_xml(f, n),
            _ => auto_fill(n),
        })
    });
    let start = t.start_tag(s);
    let name = format!("{}ser", t.prefix(s));
    let mut o = String::from_utf8_lossy(start.strip_suffix(b"/>").unwrap_or(start)).into_owned();
    if start.ends_with(b"/>") {
        o.push('>');
    }
    for &n in ser_order(to) {
        match n {
            "spPr" if !same_style => {
                o.push_str(&p.own(&series_style(to, "\u{0}")).replace('\u{0}', &fill));
                if to == ChartKind::Pie {
                    o.push_str(&p.own(&slices(model.and_then(|m| m.val.as_ref()))));
                }
                continue;
            }
            // Written with the style above.
            "marker" | "invertIfNegative" | "dPt" | "explosion" if !same_style => continue,
            "smooth" if !alike => {
                o.push_str(&p.own("<c:smooth val=\"0\"/>"));
                continue;
            }
            "extLst" | "shape" | "errBars" | "pictureOptions" if !alike => continue,
            "trendline" if from == ChartKind::Pie || p.new.grouping != ChartGrouping::Standard => {
                continue
            }
            _ => {}
        }
        for c in t.children(s) {
            let have = std::str::from_utf8(t.name(c)).unwrap_or("");
            let same_role = |a: &str, b: &str| (have == a || have == b) && (n == a || n == b);
            if have == n {
                if n == "dLbls" && (!alike || restacked) {
                    o.push_str(&without(t, c, "dLblPos"));
                } else {
                    o.push_str(&p.raw(c));
                }
            } else if same_role("cat", "xVal") || same_role("val", "yVal") {
                o.push_str(&String::from_utf8_lossy(&t.renamed(c, n)));
            }
        }
    }
    o.push_str(&format!("</{name}>"));
    o
}

/// The fill element that gives series `s` of a chart of `kind` its colour.
fn own_fill(t: &Tree<'_>, s: El, kind: ChartKind) -> Option<String> {
    let line = t.path(s, &["spPr", "ln"]);
    let from = match kind {
        ChartKind::Line => vec![line],
        ChartKind::Scatter => vec![t.path(s, &["marker", "spPr"]), line],
        ChartKind::Pie => return None,
        _ => vec![t.child(s, "spPr")],
    };
    from.into_iter()
        .flatten()
        .find_map(|e| t.child(e, "solidFill"))
        .map(|f| String::from_utf8_lossy(t.raw(f)).into_owned())
}

/// Axis `a` as the category (`cat`) or value axis of the new type.
fn converted_axis(p: &Patch<'_>, a: El, cat: bool) -> String {
    let t = p.t;
    let to = p.new.kind;
    let pos = axis_pos(to);
    let pos = if cat { pos.0 } else { pos.1 };
    let is_date = t.name(a) == b"dateAx";
    let (tag, order): (&str, &[&str]) = match (cat, to) {
        (true, ChartKind::Scatter) | (false, _) => ("valAx", &VAL_AX),
        (true, _) => ("catAx", &CAT_AX),
    };
    // Bars sit between the tick marks; points on them would cut the first and last in half.
    let recross = is_bar(to) && t.val(a, "crossBetween").as_deref() == Some("midCat");
    if t.name(a) == tag.as_bytes() && t.val(a, "axPos").as_deref() == Some(pos) && !recross {
        return p.raw(a);
    }
    if is_date && to != ChartKind::Scatter {
        // A date axis stays one.
        let base = t.span(a).start;
        return match t.child(a, "axPos") {
            Some(e) => {
                let (raw, s) = (p.raw(a), t.span(e));
                format!(
                    "{}<{}axPos val=\"{pos}\"/>{}",
                    &raw[..s.start - base],
                    t.prefix(e),
                    &raw[s.end - base..]
                )
            }
            None => p.raw(a),
        };
    }
    let pre = t.prefix(a);
    let mut o = format!("<{pre}{tag}>");
    for n in order {
        let mut any = false;
        for c in t.children(a).filter(|c| t.name(*c) == n.as_bytes()) {
            any = true;
            if *n == "axPos" {
                o.push_str(&format!("<{pre}axPos val=\"{pos}\"/>"));
            } else if *n == "crossBetween" && recross {
                o.push_str(&format!("<{pre}crossBetween val=\"between\"/>"));
            } else {
                o.push_str(&p.raw(c));
            }
        }
        if !any && *n == "crossBetween" {
            o.push_str(&format!(
                "<{pre}crossBetween val=\"{}\"/>",
                cross_between(to)
            ));
        }
    }
    o.push_str(&format!("</{pre}{tag}>"));
    o
}

/// Names, categories and values of the series, and series added.
fn sources(p: &mut Patch<'_>) {
    let (t, l, cur, new) = (p.t, p.l, p.cur, p.new);
    // Formulas a row or column edit moved, for places the model does not read (error bars,
    // data label ranges).
    let mut map: FxHashMap<&str, &str> = FxHashMap::default();
    let mut seen: Vec<El> = Vec::new();
    let mut relinked = false;
    let mut kept = new.series.iter().filter(|s| s.file_id.is_some());
    for (&(g, s), c) in l.series.iter().zip(&cur.series) {
        let Some(n) = kept.next() else { break };
        let kind = kind_of(t, l.groups[g]);
        let order = ser_order(kind);
        let (cat, val) = data_tags(kind);
        for (tag, old, new) in [
            ("tx", &c.name, &n.name),
            (cat, &c.cat, &n.cat),
            (val, &c.val, &n.val),
        ] {
            let e = t.child(s, tag);
            if let Some(f) = e.and_then(|e| t.descendants(e).find(|d| t.name(*d) == b"f")) {
                seen.push(f);
            }
            if same(old, new) {
                continue;
            }
            match (old, new) {
                (Some(a), Some(b)) if !b.edited => {
                    if let (Some(x), Some(y)) = (&a.formula, &b.formula) {
                        map.insert(x, y);
                    }
                }
                _ => relinked = true,
            }
            let Some(n) = new else {
                if let Some(e) = e {
                    p.ed.remove(t, e);
                }
                continue;
            };
            if e.is_some_and(|e| p.set_formula(e, n)) {
                continue;
            }
            let mut x = String::new();
            match tag {
                "tx" => x = tx_xml(n, None),
                _ => data_xml(&mut x, tag, n, tag != "cat"),
            }
            match e {
                Some(e) => {
                    let x = p.own(&x);
                    p.ed.replace(t.span(e), x);
                }
                None => p.insert(s, order, tag, &x),
            }
        }
    }
    // Series added: after the first group's, numbered past every other.
    if let Some(&g) = l.groups.first() {
        let next = l
            .series
            .iter()
            .flat_map(|(_, s)| [t.val(*s, "idx"), t.val(*s, "order")])
            .flatten()
            .filter_map(|v| v.trim().parse::<u32>().ok())
            .max()
            .map_or(0, |m| m as usize + 1);
        let mut x = String::new();
        let added = new.series.iter().filter(|s| s.file_id.is_none());
        for (n, s) in added.enumerate() {
            x.push_str(&ser_xml(kind_of(t, g), next + n, s));
        }
        if !x.is_empty() {
            relinked = true;
            p.insert(g, &GROUP, "ser", &x);
            let added = new.series.len() - kept_count(new);
            let at = l.series.iter().filter(|(g, _)| *g == 0).count();
            if cur.kind != ChartKind::Pie {
                legend_entries(p, |i| Some(if i >= at { i + added } else { i }));
            }
        }
    }
    relinked |= cur.series.len() > kept_count(new);
    for f in t.descendants(l.chart).filter(|d| t.name(*d) == b"f") {
        if seen.contains(&f) || in_title(t, l, f) {
            continue;
        }
        if let Some(n) = map.get(t.text(f).trim()) {
            p.ed.set_text(t, f, n);
        }
    }
    // The chart of a pivot table that now plots other cells is an ordinary chart.
    if relinked {
        for e in [
            t.child(Tree::ROOT, "pivotSource"),
            t.child(l.chart, "pivotFmts"),
        ]
        .into_iter()
        .flatten()
        {
            p.ed.remove(t, e);
        }
    }
}

fn kept_count(c: &Chart) -> usize {
    c.series.iter().filter(|s| s.file_id.is_some()).count()
}

/// Whether `f` is inside a title (the step after this one sets those).
fn in_title(t: &Tree<'_>, l: &Layout, f: El) -> bool {
    std::iter::once(&l.chart)
        .chain(&l.axes)
        .filter_map(|e| t.child(*e, "title"))
        .any(|e| t.span(e).contains(&t.span(f).start))
}

fn titles(p: &mut Patch<'_>) {
    let (t, l, cur, new) = (p.t, p.l, p.cur, p.new);
    p.set_title(l.chart, &CHART, &cur.title, &new.title, false);
    if cur.title.is_some() != new.title.is_some() {
        let gone = if new.title.is_some() { "0" } else { "1" };
        p.set(l.chart, &CHART, "autoTitleDeleted", gone);
    }
    let bar = new.kind == ChartKind::Bar;
    let (cat, val) = p.first_axes();
    let val2 = l.secondary_group(t).and_then(|g| l.axes_of(t, g).1);
    if let Some(a) = cat {
        p.set_title(a, &CAT_AX, &cur.cat_title, &new.cat_title, bar);
    }
    if let Some(a) = val {
        p.set_title(a, &VAL_AX, &cur.val_title, &new.val_title, !bar);
    }
    if let Some(a) = val2 {
        p.set_title(a, &VAL_AX, &cur.val2_title, &new.val2_title, !bar);
    }
}

fn legend(p: &mut Patch<'_>) {
    let (t, l, cur, new) = (p.t, p.l, p.cur, p.new);
    match (t.child(l.chart, "legend"), new.legend) {
        (Some(e), false) => p.ed.remove(t, e),
        (None, true) => p.insert(l.chart, &CHART, "legend", &legend_xml(new.legend_pos)),
        (Some(e), true) if cur.legend_pos != new.legend_pos => {
            p.set(e, &LEGEND, "legendPos", legend_val(new.legend_pos));
            // A place set by hand would override the side.
            if let Some(m) = t.child(e, "layout") {
                p.ed.remove(t, m);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart_model::tests::COMBO;
    use vg_core::{ChartAnchor, ChartRef, ChartSeries, LegendPos};

    /// The repository's column chart, with things the model does not know: data labels, error
    /// bars, a trend line and formatting on every level.
    fn column() -> String {
        let x = include_str!("../../../testdata/xlsx/src/charts/xl/charts/chart1.xml");
        x.replacen(
            "<c:invertIfNegative val=\"0\"/>",
            "<c:invertIfNegative val=\"0\"/><c:dLbls><c:dLblPos val=\"outEnd\"/><c:showVal val=\"1\"/></c:dLbls><c:trendline><c:trendlineType val=\"linear\"/></c:trendline><c:errBars><c:errBarType val=\"both\"/><c:errValType val=\"cust\"/><c:plus><c:numRef><c:f>Data!$C$2:$C$11</c:f></c:numRef></c:plus></c:errBars>",
            1,
        )
    }

    fn pie() -> &'static str {
        include_str!("../../../testdata/xlsx/src/charts/xl/charts/chart3.xml")
    }

    fn model(x: &str) -> Chart {
        parse_chart(
            x.as_bytes(),
            ChartAnchor::cells(0, 0, 9, 9),
            &Theme::default(),
        )
        .unwrap()
    }

    /// Patches `x` and checks that the part reads back as the model asked for.
    fn patch(x: &str, new: &Chart) -> String {
        let out = patch_chart(x.as_bytes(), new, &Theme::default()).unwrap();
        let out = String::from_utf8(out).unwrap();
        let mut back = model(&out);
        let mut want = new.clone();
        for c in [&mut back, &mut want] {
            if !c.legend {
                c.legend_pos = LegendPos::Right;
            }
            for s in &mut c.series {
                s.file_id = None;
                // Regenerated slices are coloured one by one; automatic colours are written.
                s.point_fills.clear();
                s.fill = SeriesFill::Auto;
                s.color_no = 0;
            }
        }
        assert_eq!(back, want, "{out}");
        let bad = schema_problems(&out);
        assert!(bad.is_empty(), "{bad:?} in {out}");
        out
    }

    /// Children that are out of order, repeated or not allowed in series, axes and groups.
    fn schema_problems(x: &str) -> Vec<String> {
        let t = Tree::parse(x.as_bytes()).unwrap();
        let l = Layout::of(&t).unwrap();
        let mut bad = Vec::new();
        let mut check = |e: El, order: &[&str], many: &[&str]| {
            let mut last = 0;
            let mut seen = Vec::new();
            for c in t.children(e) {
                let n = std::str::from_utf8(t.name(c)).unwrap();
                match order.iter().position(|o| *o == n) {
                    None => bad.push(format!("{n} not allowed")),
                    Some(i) if i < last => bad.push(format!("{n} out of order")),
                    Some(i) => last = i,
                }
                if seen.contains(&n) && !many.contains(&n) {
                    bad.push(format!("{n} twice"));
                }
                seen.push(n);
            }
        };
        check(l.chart, &CHART, &[]);
        for &g in &l.groups {
            check(g, &GROUP, &["ser", "axId"]);
        }
        for &(g, s) in &l.series {
            check(
                s,
                ser_order(kind_of(&t, l.groups[g])),
                &["dPt", "trendline", "errBars"],
            );
        }
        for &a in &l.axes {
            let o = if t.name(a) == b"valAx" {
                VAL_AX
            } else {
                CAT_AX
            };
            check(a, &o, &[]);
        }
        // Every axis id names one axis, and the other way round.
        for g in 0..l.groups.len() {
            for id in l.axis_ids(&t, g) {
                if l.axis(&t, &id).is_none() {
                    bad.push(format!("axis {id} missing"));
                }
            }
        }
        for &a in &l.axes {
            let id = t.val(a, "axId").unwrap();
            if !(0..l.groups.len()).any(|g| l.axis_ids(&t, g).contains(&id)) {
                bad.push(format!("axis {id} unused"));
            }
        }
        bad
    }

    fn range(f: &str) -> Option<ChartSource> {
        Some(ChartSource::of(ChartRef::parse(f).unwrap()))
    }

    #[test]
    fn nothing_to_do_changes_nothing() {
        for x in [column().as_str(), pie(), COMBO] {
            assert_eq!(patch(x, &model(x)), x);
        }
    }

    #[test]
    fn a_range_edit_changes_one_series_only() {
        let x = column();
        let mut m = model(&x);
        // The second series now reads what the first one does; the first is left alone.
        m.series[1].val = range("Data!$B$2:$B$11");
        let mut out = patch(&x, &m);
        assert!(!out.contains("<c:v>125</c:v>"), "stale cache dropped");
        assert!(out.contains("<c:v>210</c:v>"), "other cache kept");
        // The error bars keep their own range: this was not a move.
        assert!(out.contains("<c:plus><c:numRef><c:f>Data!$C$2:$C$11</c:f>"));
        assert!(out.contains("c16:uniqueId"));
        // Changing it back, only the cache is missing.
        m.series[1].val = range("Data!$C$2:$C$11");
        out = patch(&out, &m);
        let i = x.rfind("<c:numCache>").unwrap();
        let j = x.rfind("</c:numCache>").unwrap() + "</c:numCache>".len();
        assert_eq!(out, format!("{}{}", &x[..i], &x[j..]));
    }

    #[test]
    fn moved_ranges_move_everywhere() {
        let x = column();
        let mut m = model(&x);
        let v = m.series[1].val.as_mut().unwrap();
        v.formula = Some("Data!$C$2:$C$14".into());
        v.range = ChartRef::parse("Data!$C$2:$C$14");
        let out = patch(&x, &m);
        assert_eq!(out, x.replace("Data!$C$2:$C$11", "Data!$C$2:$C$14"));
    }

    #[test]
    fn titles_keep_their_formatting() {
        let x = column();
        let mut m = model(&x);
        m.title = Some(ChartSource::text("P&L <2024>"));
        let out = patch(&x, &m);
        assert_eq!(out, x.replace("Sales &amp; costs", "P&amp;L &lt;2024&gt;"));
        // Several runs and paragraphs become one run.
        let many = x.replace(
            "<a:t>Sales &amp; costs</a:t></a:r></a:p>",
            "<a:t>Sales</a:t></a:r><a:br/><a:r><a:t>and</a:t></a:r></a:p><a:p><a:r><a:t>costs</a:t></a:r></a:p>",
        );
        assert_ne!(many, x);
        assert_eq!(
            model(&many).title,
            Some(ChartSource::text("Salesand costs"))
        );
        assert_eq!(patch(&many, &m), out);
        // To a cell reference, away, and back.
        m.title = range("Data!$B$1");
        let out = patch(&out, &m);
        assert!(out
            .contains("<c:title><c:tx><c:strRef><c:f>Data!$B$1</c:f></c:strRef></c:tx><c:overlay"));
        m.title = None;
        let out = patch(&out, &m);
        assert!(
            out.contains("<c:chart><c:autoTitleDeleted val=\"1\"/>"),
            "{out}"
        );
        m.title = Some(ChartSource::text("New"));
        m.cat_title = Some(ChartSource::text("Month"));
        m.val_title = range("Data!$C$1");
        let out = patch(&out, &m);
        assert!(out.contains("<c:autoTitleDeleted val=\"0\"/>"));
        m.cat_title = None;
        patch(&out, &m);
    }

    #[test]
    fn legends_come_go_and_move() {
        let x = column();
        let mut m = model(&x);
        m.legend_pos = LegendPos::Top;
        let out = patch(&x, &m);
        assert_eq!(
            out,
            x.replace("<c:legendPos val=\"b\"/>", "<c:legendPos val=\"t\"/>")
        );
        m.legend = false;
        m.legend_pos = LegendPos::Right;
        let out = patch(&x, &m);
        assert!(!out.contains("legend"));
        m.legend = true;
        m.legend_pos = LegendPos::Left;
        patch(&out, &m);
    }

    #[test]
    fn every_type_becomes_every_other() {
        use ChartKind::*;
        let col = column();
        for x in [col.as_str(), pie(), COMBO] {
            for a in [Column, Bar, Line, Area, Pie, Scatter] {
                for g in [
                    ChartGrouping::Standard,
                    ChartGrouping::Stacked,
                    ChartGrouping::PercentStacked,
                ] {
                    let mut m = model(x);
                    m.set_type(a, g);
                    let out = patch(x, &m);
                    if !is_bar(a) || g != ChartGrouping::Standard {
                        assert!(!out.contains("outEnd"), "{a:?}: label position not allowed");
                    }
                    for b in [Column, Bar, Line, Area, Pie, Scatter] {
                        let mut m = model(&out);
                        m.set_type(b, ChartGrouping::Standard);
                        patch(&out, &m);
                    }
                }
            }
        }
    }

    #[test]
    fn a_type_change_keeps_colours_and_labels() {
        let mut m = model(COMBO);
        m.set_type(ChartKind::Line, ChartGrouping::Standard);
        let out = patch(COMBO, &m);
        // The theme colour stays one, now on the line.
        assert!(out.contains("<a:ln w=\"28575\" cap=\"rnd\"><a:solidFill><a:schemeClr val=\"accent2\"><a:lumMod val=\"75000\"/>"), "{out}");
        assert!(out.contains("<a:srgbClr val=\"FF0000\"/>"));
        assert!(!out.contains("barChart") && out.matches("<c:lineChart>").count() == 1);
        assert_eq!(model(&out).cat_title, Some(ChartSource::text("Month")));
        let x = column();
        let mut m = model(&x);
        m.set_type(ChartKind::Line, ChartGrouping::Standard);
        let out = patch(&x, &m);
        assert!(out.contains("<c:showVal val=\"1\"/>") && out.contains("printSettings"));
        assert!(out.contains("c14:style"));
    }

    #[test]
    fn series_are_removed_and_added() {
        let x = column();
        let mut m = model(&x);
        m.remove_series(0);
        m.add_series(ChartSeries {
            name: Some(ChartSource::text("Plan & more")),
            cat: range("Data!$A$2:$A$11"),
            val: range("Data!$B$2:$B$11"),
            ..ChartSeries::default()
        });
        let out = patch(&x, &m);
        assert!(out.contains(
            "<c:idx val=\"2\"/><c:order val=\"2\"/><c:tx><c:v>Plan &amp; more</c:v></c:tx>"
        ));
        // A series' own parts come and go.
        let mut m = model(&out);
        m.series[1].name = None;
        m.series[1].cat = None;
        let out = patch(&out, &m);
        m.series[1].cat = range("Data!$A$2:$A$11");
        m.series[1].name = range("Data!$B$1");
        patch(&out, &m);
    }

    #[test]
    fn a_combination_loses_a_group_with_its_series() {
        let mut m = model(COMBO);
        m.remove_series(1);
        let out = patch(COMBO, &m);
        assert!(
            !out.contains("lineChart") && out.matches("Ax>").count() == 4,
            "{out}"
        );
        let mut m = model(COMBO);
        m.remove_series(0);
        assert_eq!(m.val_title, Some(ChartSource::text("Rate")));
        // The category title sat on the axis that went: it is written on the one that stayed.
        let out = patch(COMBO, &m);
        assert!(out.contains("<c:delete val=\"0\"/>"), "{out}");
        assert!(out.contains("Month"));
        // Everything replaced at once.
        let mut m = model(COMBO);
        m.remove_series(1);
        m.remove_series(0);
        m.add_series(ChartSeries {
            val: range("S!$D$2:$D$5"),
            ..ChartSeries::default()
        });
        patch(COMBO, &m);
    }

    #[test]
    fn a_pivot_chart_given_other_cells_is_unlinked() {
        let x = column()
            .replace(
                "<c:chart>",
                "<c:pivotSource><c:name>P</c:name><c:fmtId val=\"0\"/></c:pivotSource><c:chart>",
            )
            .replace("<c:plotArea>", "<c:pivotFmts/><c:plotArea>");
        let mut m = model(&x);
        m.legend = false;
        assert!(patch(&x, &m).contains("pivotSource"));
        m.series[0].val = range("Data!$C$2:$C$5");
        assert!(!patch(&x, &m).contains("pivot"));
    }

    #[test]
    fn other_namespace_prefixes() {
        // As openpyxl writes it: the chart namespace is the default one, DrawingML's is
        // declared where it is used.
        let x = column()
            .replace("<c:", "<")
            .replace("</c:", "</")
            .replace("xmlns:c=", "xmlns=")
            .replace(
                " xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\"",
                "",
            );
        assert!(x.starts_with("<?xml") && x.contains("<chartSpace xmlns=\"http"));
        let mut m = model(&x);
        m.set_type(ChartKind::Scatter, ChartGrouping::Standard);
        m.val_title = Some(ChartSource::text("Y"));
        m.add_series(ChartSeries {
            val: range("Data!$C$2:$C$5"),
            ..ChartSeries::default()
        });
        let out = patch(&x, &m);
        assert!(!out.contains("c:ser") && out.contains("<xVal>"), "{out}");
        assert_eq!(out.matches("xmlns:a=").count(), 1);
        let y = column()
            .replace("<a:", "<d:")
            .replace("</a:", "</d:")
            .replace("xmlns:a=", "xmlns:d=");
        let out = patch(&y, &{
            let mut m = model(&y);
            m.set_type(ChartKind::Line, ChartGrouping::Stacked);
            m.title = None;
            m
        });
        assert!(!out.contains("<a:") && out.contains("<d:ln "));
    }

    #[test]
    fn an_empty_part_takes_edits() {
        let x = "<c:chartSpace xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\"><c:chart/></c:chartSpace>";
        let mut m = model(x);
        m.title = Some(ChartSource::text("T"));
        m.legend = true;
        let out = patch(x, &m);
        assert!(out.contains("<c:autoTitleDeleted val=\"0\"/>"), "{out}");
        assert!(patch_chart(b"<nope/>", &m, &Theme::default()).is_none());
        assert!(patch_chart(b"<c:chartSpace>", &m, &Theme::default()).is_none());
    }

    #[test]
    fn titles_leave_out_characters_xml_cannot_hold() {
        let x = column();
        let mut m = model(&x);
        m.title = Some(ChartSource::text("A\u{1}B\u{FFFF}"));
        let out = patch_chart(x.as_bytes(), &m, &Theme::default()).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("<a:t>AB</a:t>") && !out.contains('\u{1}'));
    }

    #[test]
    fn a_range_edit_without_caches_leaves_error_bars_alone() {
        let mut x = column();
        while let Some(i) = x.find("<c:numCache>") {
            let j = x.find("</c:numCache>").unwrap() + "</c:numCache>".len();
            x.replace_range(i..j, "");
        }
        let bars = "<c:plus><c:numRef><c:f>Data!$C$2:$C$11</c:f>";
        let mut m = model(&x);
        m.series[1].val = range("Data!$C$2:$C$5");
        assert!(patch(&x, &m).contains(bars));
        // A row edit moves them.
        let mut m = model(&x);
        let v = m.series[1].val.as_mut().unwrap();
        v.formula = Some("Data!$C$2:$C$14".into());
        v.range = ChartRef::parse("Data!$C$2:$C$14");
        assert!(!patch(&x, &m).contains(bars));
    }

    #[test]
    fn legend_entries_follow_their_series() {
        let entry = |i: u32| {
            format!("<c:legendEntry><c:idx val=\"{i}\"/><c:delete val=\"1\"/></c:legendEntry>")
        };
        let x = COMBO.replace(
            "<c:legendPos val=\"t\"/>",
            &format!("<c:legendPos val=\"t\"/>{}", entry(1)),
        );
        let mut m = model(&x);
        m.remove_series(0);
        assert!(patch(&x, &m).contains(&entry(0)));
        let mut m = model(&x);
        m.remove_series(1);
        assert!(!patch(&x, &m).contains("legendEntry"));
        // One added to the bars comes before the line.
        let mut m = model(&x);
        m.add_series(ChartSeries {
            val: range("S!$D$2:$D$5"),
            ..ChartSeries::default()
        });
        assert!(patch(&x, &m).contains(&entry(2)));
        let mut m = model(&x);
        m.set_type(ChartKind::Pie, ChartGrouping::Standard);
        assert!(!patch(&x, &m).contains("legendEntry"));
    }

    #[test]
    fn axis_titles_turn_with_the_bars() {
        let x = include_str!("../../../testdata/xlsx/src/charts_combo/xl/charts/chart1.xml");
        let rots = |x: &str| {
            let t = Tree::parse(x.as_bytes()).unwrap();
            let l = Layout::of(&t).unwrap();
            let (c, v) = l.axes_of(&t, 0);
            [c, v].map(|a| {
                let b = t.path(a.unwrap(), &["title", "tx", "rich", "bodyPr"]);
                t.attr(b.unwrap(), "rot").unwrap()
            })
        };
        assert_eq!(rots(x), ["0", "-5400000"]);
        let mut m = model(x);
        m.set_type(ChartKind::Bar, ChartGrouping::Standard);
        let bar = patch(x, &m);
        assert_eq!(rots(&bar), ["-5400000", "0"]);
        // In place, from a chart that is one group already.
        let mut m = model(&bar);
        m.set_type(ChartKind::Column, ChartGrouping::Stacked);
        assert_eq!(rots(&patch(&bar, &m)), ["0", "-5400000"]);
    }

    /// Parts cut short, with bytes missing, or with elements missing, doubled or put inside each
    /// other: read or refused, and edited or refused, never a panic.
    #[test]
    fn damaged_parts_do_not_panic() {
        let edit = |x: &[u8]| {
            let th = Theme::default();
            let Some(old) = parse_chart(x, ChartAnchor::cells(0, 0, 1, 1), &th) else {
                return false;
            };
            for k in [ChartKind::Bar, ChartKind::Scatter, ChartKind::Pie] {
                let mut m = old.clone();
                m.remove_series(0);
                m.add_series(ChartSeries {
                    val: range("S!$A$1:$A$3"),
                    ..ChartSeries::default()
                });
                m.title = Some(ChartSource::text("T"));
                m.cat_title = None;
                m.val_title = range("S!$A$1");
                m.legend = !m.legend;
                if k != ChartKind::Bar {
                    m.set_type(k, ChartGrouping::Stacked);
                }
                if let Some(out) = patch_chart(x, &m, &th) {
                    assert!(Tree::parse(&out).is_some());
                }
            }
            true
        };
        let x = COMBO.as_bytes();
        for n in (0..x.len()).step_by(7) {
            assert!(!edit(&x[..n]), "cut at {n}");
            let mut y = x.to_vec();
            y.remove(n);
            edit(&y);
        }
        let t = Tree::parse(x).unwrap();
        for e in t.descendants(Tree::ROOT) {
            let (s, raw) = (t.span(e), t.raw(e));
            for with in [
                Vec::new(),
                raw.repeat(2),
                t.renamed(e, "ser"),
                t.renamed(e, "title"),
            ] {
                let mut ed = Edits::default();
                ed.replace(s.clone(), with);
                assert!(edit(&ed.apply(x)));
            }
            let inner = t.inner(e);
            let mut ed = Edits::default();
            ed.replace(inner.start..inner.start, raw);
            edit(&ed.apply(x));
        }
    }
}
