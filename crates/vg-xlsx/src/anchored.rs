//! Rewrites of the carried-over parts that are tied to cell addresses and kept as XML bytes:
//! legacy comments (`<comment ref>`), threaded comments (`<threadedComment ref>`), the VML note
//! shapes (`<x:Row>`, `<x:Column>`, `<x:Anchor>`) and `<conditionalFormatting>` blocks.
//!
//! Each function streams over the part and changes only what moved, so an edit that leaves an
//! element where it was leaves its bytes untouched. They return `None` when the part is not
//! something they understand; the caller then drops the whole part rather than keep stale
//! addresses.
use crate::keep::{has_references, AxisRemap, FormulaEdit, Rect};
use quick_xml::escape::escape;
use quick_xml::events::{BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};
use rustc_hash::FxHashSet;

/// Where a rectangle of the opened file is now; `None` when it is gone.
pub(crate) type Mapper<'a> = &'a dyn Fn(Rect) -> Option<Rect>;

/// The mapper of `m` for a grid of `rows` x `cols`.
pub(crate) fn mapper(
    m: &dyn AxisRemap,
    rows: u32,
    cols: u32,
) -> impl Fn(Rect) -> Option<Rect> + '_ {
    move |r| r.remap(m).and_then(|r| r.clamp(rows, cols))
}

fn attr(e: &BytesStart<'_>, key: &str) -> Option<String> {
    e.attributes()
        .with_checks(false)
        .flatten()
        .find(|a| a.key.as_ref() == key.as_bytes())
        .and_then(|a| a.unescape_value().ok().map(|v| v.into_owned()))
}

/// `e` with attribute `key` set to `val` (the others copied as they are, in order).
fn with_attr(e: &BytesStart<'_>, key: &str, val: &str) -> BytesStart<'static> {
    let mut b = BytesStart::new(String::from_utf8_lossy(e.name().as_ref()).into_owned());
    for a in e.attributes().with_checks(false).flatten() {
        if a.key.as_ref() == key.as_bytes() {
            b.push_attribute((key, val));
        } else {
            b.push_attribute(a);
        }
    }
    b
}

/// Number of elements called `name` (local name) in `xml`.
pub(crate) fn count_elements(xml: &[u8], name: &[u8]) -> usize {
    let mut r = Reader::from_reader(xml);
    let mut n = 0;
    loop {
        match r.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) if e.local_name().as_ref() == name => n += 1,
            Ok(Event::Eof) | Err(_) => return n,
            _ => {}
        }
    }
}

/// Moves the `ref` of every `<name ref="A1">` element (legacy `comment`, `threadedComment`)
/// through `map` and removes those whose cell is gone (with their content). Returns the new
/// part and how many elements are left.
pub(crate) fn remap_ref_elements(
    xml: &[u8],
    name: &[u8],
    map: Mapper<'_>,
) -> Option<(Vec<u8>, usize)> {
    let mut r = Reader::from_reader(xml);
    let mut w = Writer::new(Vec::with_capacity(xml.len()));
    let (mut left, mut skip) = (0usize, 0usize);
    // What to do with one element: keep as is, replace its start tag, or drop it.
    enum Act {
        Keep,
        Move(BytesStart<'static>),
        Drop,
    }
    let act = |e: &BytesStart<'_>| -> Act {
        let Some(v) = attr(e, "ref") else {
            return Act::Keep;
        };
        let Some(rect) = crate::util::parse_rect(v.as_bytes()) else {
            return Act::Keep;
        };
        match map(rect) {
            None => Act::Drop,
            Some(n) if n == rect => Act::Keep,
            Some(n) => Act::Move(with_attr(e, "ref", &n.to_a1())),
        }
    };
    loop {
        let ev = r.read_event().ok()?;
        if skip > 0 {
            match ev {
                Event::Start(_) => skip += 1,
                Event::End(_) => skip -= 1,
                Event::Eof => return None,
                _ => {}
            }
            continue;
        }
        match ev {
            Event::Eof => break,
            Event::Start(e) if e.local_name().as_ref() == name => match act(&e) {
                Act::Keep => {
                    left += 1;
                    w.write_event(Event::Start(e)).ok()?;
                }
                Act::Move(n) => {
                    left += 1;
                    w.write_event(Event::Start(n)).ok()?;
                }
                Act::Drop => skip = 1,
            },
            Event::Empty(e) if e.local_name().as_ref() == name => match act(&e) {
                Act::Keep => {
                    left += 1;
                    w.write_event(Event::Empty(e)).ok()?;
                }
                Act::Move(n) => {
                    left += 1;
                    w.write_event(Event::Empty(n)).ok()?;
                }
                Act::Drop => {}
            },
            other => w.write_event(other).ok()?,
        }
    }
    Some((w.into_inner(), left))
}

/// Position of `needle` in `hay` at or after `from`.
fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Start and end (exclusive) of the next `<..shape ..>..</..shape>` element at or after `from`
/// in the lower-cased VML, and the element's inner start. `Err` for a shape that is not a
/// plain, closed element.
fn next_shape(low: &[u8], from: usize) -> Result<Option<(usize, usize)>, ()> {
    let mut i = from;
    while let Some(lt) = find(low, b"<", i) {
        i = lt + 1;
        // Optional namespace prefix, then the local name.
        let mut j = lt + 1;
        while low
            .get(j)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            j += 1;
        }
        let (name_start, prefixed) = if low.get(j) == Some(&b':') {
            (j + 1, true)
        } else {
            (lt + 1, false)
        };
        let _ = prefixed;
        if !low[name_start..].starts_with(b"shape") {
            continue;
        }
        let after = name_start + 5;
        if !matches!(
            low.get(after),
            Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
        ) {
            continue; // shapetype, shapelayout, ...
        }
        let open_end = find(low, b">", after).ok_or(())?;
        if low[open_end - 1] == b'/' {
            return Ok(Some((lt, open_end + 1)));
        }
        // The matching end tag; shapes do not nest in note drawings.
        let mut k = open_end;
        loop {
            let close = find(low, b"</", k).ok_or(())?;
            let mut m = close + 2;
            while low
                .get(m)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b':')
            {
                m += 1;
            }
            let tag = &low[close + 2..m];
            let local = tag.rsplit(|c| *c == b':').next().unwrap_or(tag);
            let end = find(low, b">", m).ok_or(())? + 1;
            if local == b"shape" {
                return Ok(Some((lt, end)));
            }
            if low[open_end..close]
                .windows(6)
                .any(|w| w == b"<v:sha" || w == b"<shape")
            {
                return Err(());
            }
            k = end;
        }
    }
    Ok(None)
}

/// Inner text of the first `<..tag>text</..tag>` of `block` (lower-case `low` of the same
/// bytes) as (start, end) positions.
fn tag_text(low: &[u8], tag: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while let Some(lt) = find(low, b"<", i) {
        i = lt + 1;
        let mut j = lt + 1;
        while low
            .get(j)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            j += 1;
        }
        let name_start = if low.get(j) == Some(&b':') {
            j + 1
        } else {
            lt + 1
        };
        if low[name_start..].starts_with(tag) && low.get(name_start + tag.len()) == Some(&b'>') {
            let from = name_start + tag.len() + 1;
            let to = find(low, b"</", from)?;
            return Some((from, to));
        }
    }
    None
}

/// Moves the note shapes of a VML drawing: `<x:Row>`/`<x:Column>` follow the cell and the
/// `<x:Anchor>` box keeps its offset from the cell; the shape of a cell that is gone is removed.
pub(crate) fn remap_vml(vml: &[u8], map: Mapper<'_>) -> Option<Vec<u8>> {
    let low = vml.to_ascii_lowercase();
    let mut out = Vec::with_capacity(vml.len());
    let mut pos = 0;
    while let Some((s, e)) = next_shape(&low, pos).ok()? {
        out.extend_from_slice(&vml[pos..s]);
        pos = e;
        let (b, lb) = (&vml[s..e], &low[s..e]);
        let note = find(lb, b"objecttype=\"note\"", 0).is_some()
            || find(lb, b"objecttype='note'", 0).is_some();
        if !note {
            out.extend_from_slice(b);
            continue;
        }
        let num = |tag: &[u8]| -> Option<((usize, usize), u32)> {
            let span = tag_text(lb, tag)?;
            let v = std::str::from_utf8(&b[span.0..span.1])
                .ok()?
                .trim()
                .parse()
                .ok()?;
            Some((span, v))
        };
        let (row_span, row) = num(b"row")?;
        let (col_span, col) = num(b"column")?;
        let cell = Rect {
            r0: row,
            c0: col,
            r1: row,
            c1: col,
        };
        let Some(n) = map(cell) else {
            continue; // the cell was deleted: so is its note
        };
        if n == cell {
            out.extend_from_slice(b);
            continue;
        }
        let (dr, dc) = (
            i64::from(n.r0) - i64::from(row),
            i64::from(n.c0) - i64::from(col),
        );
        // Replacements as (start, end, text), applied from the back.
        let mut reps: Vec<(usize, usize, String)> = vec![
            (row_span.0, row_span.1, n.r0.to_string()),
            (col_span.0, col_span.1, n.c0.to_string()),
        ];
        if let Some(a) = tag_text(lb, b"anchor") {
            let text = std::str::from_utf8(&b[a.0..a.1]).ok()?;
            let mut v: Vec<i64> = text
                .split(',')
                .map(|t| t.trim().parse::<i64>().ok())
                .collect::<Option<_>>()?;
            if v.len() != 8 {
                return None;
            }
            // left col, left offset, top row, top offset, right col, right offset, bottom row, ...
            v[0] = (v[0] + dc).max(0);
            v[4] = (v[4] + dc).max(0);
            v[2] = (v[2] + dr).max(0);
            v[6] = (v[6] + dr).max(0);
            let t: Vec<String> = v.iter().map(i64::to_string).collect();
            reps.push((a.0, a.1, t.join(", ")));
        }
        reps.sort_by_key(|r| std::cmp::Reverse(r.0));
        let mut nb = b.to_vec();
        for (a, z, t) in reps {
            nb.splice(a..z, t.into_bytes());
        }
        out.extend_from_slice(&nb);
    }
    out.extend_from_slice(&vml[pos..]);
    Some(out)
}

struct Block {
    open: BytesStart<'static>,
    /// Rows and columns the formulas' anchor moved by (see [`reanchor`]).
    shift: (i64, i64),
    dead: bool,
    body: Vec<Event<'static>>,
    rules: usize,
    rule: Option<Rule>,
}

struct Rule {
    events: Vec<Event<'static>>,
    bad: bool,
    formula: Option<String>,
}

impl Rule {
    /// The id of the extended rule that goes with this one (see [`crate::x14`]).
    fn link(&self) -> Option<String> {
        self.events.windows(2).find_map(|w| match w {
            [Event::Start(e), Event::Text(t)] if e.name().as_ref() == b"x14:id" => {
                Some(String::from_utf8_lossy(t).into_owned())
            }
            _ => None,
        })
    }
}

/// Smallest `x` in `lo..=hi` for which `ok(x)` holds (`ok` is false up to a point and true from
/// there on; it holds at `hi`).
fn first_true(lo: u32, hi: u32, ok: impl Fn(u32) -> bool) -> u32 {
    let (mut a, mut b) = (lo, hi);
    while a < b {
        let mid = a + (b - a) / 2;
        if ok(mid) {
            b = mid;
        } else {
            a = mid + 1;
        }
    }
    a
}

/// Formulas of a conditional format are written for the top-left cell of its first range. When
/// rows or columns at the start of the area are deleted the area's new top-left cell is an old
/// cell further down or to the right: how far from the old anchor, as (rows, columns). `None`
/// when no range survives.
pub(crate) fn reanchor(old: &[Rect], m: &dyn AxisRemap, map: Mapper<'_>) -> Option<(i64, i64)> {
    let first = old.first()?;
    let k = old.iter().find(|r| map(**r).is_some())?;
    let r = first_true(k.r0, k.r1, |x| m.rows(k.r0, x).is_some());
    let c = first_true(k.c0, k.c1, |x| m.cols(k.c0, x).is_some());
    Some((
        i64::from(r) - i64::from(first.r0),
        i64::from(c) - i64::from(first.c0),
    ))
}

/// Text of a formula after the edit; `None` when it must go (the rule with it).
pub(crate) fn edit_formula(text: &str, shift: (i64, i64), m: &dyn AxisRemap) -> Option<String> {
    let probe = format!("<f>{}</f>", escape(text));
    if !has_references(probe.as_bytes()) {
        return Some(text.to_string());
    }
    match m.formula(text, shift.0, shift.1) {
        FormulaEdit::Same => Some(text.to_string()),
        FormulaEdit::Changed(t) => Some(t),
        FormulaEdit::Unsupported => None,
    }
}

/// The texts of the `<formula1>`, `<formula2>` elements of a validation's content.
pub(crate) fn formula_texts(body: &[u8]) -> Vec<String> {
    let mut v = Vec::new();
    let mut r = Reader::from_reader(body);
    let mut cur: Option<String> = None;
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) if is_formula(&e) => cur = Some(String::new()),
            Ok(Event::Text(t)) => {
                if let (Some(c), Ok(s)) = (cur.as_mut(), t.unescape()) {
                    c.push_str(&s);
                }
            }
            Ok(Event::End(_)) => v.extend(cur.take()),
            Ok(Event::Eof) | Err(_) => return v,
            _ => {}
        }
    }
}

fn is_formula(e: &BytesStart<'_>) -> bool {
    matches!(e.local_name().as_ref(), b"formula1" | b"formula2")
}

/// The content of a validation (`<formula1>`, `<formula2>`) with its formulas rewritten by
/// `m.formula`, untouched when none refers to a cell. `None` when one cannot be rewritten or the
/// content is not understood: the validation goes.
pub(crate) fn remap_validation_body(
    body: &[u8],
    shift: (i64, i64),
    m: &dyn AxisRemap,
) -> Option<Vec<u8>> {
    if !has_references(body) {
        return Some(body.to_vec());
    }
    let mut r = Reader::from_reader(body);
    let mut w = Writer::new(Vec::with_capacity(body.len()));
    let mut formula: Option<String> = None;
    loop {
        match r.read_event().ok()? {
            Event::Eof => break,
            Event::Start(e) => {
                if formula.is_some() {
                    return None;
                }
                formula = is_formula(&e).then(String::new);
                w.write_event(Event::Start(e)).ok()?;
            }
            Event::Text(t) => match formula.as_mut() {
                Some(f) => f.push_str(&t.unescape().ok()?),
                None => w.write_event(Event::Text(t)).ok()?,
            },
            Event::End(e) => {
                if let Some(f) = formula.take() {
                    let n = edit_formula(&f, shift, m)?;
                    w.write_event(Event::Text(BytesText::from_escaped(escape(n.as_str()))))
                        .ok()?;
                }
                w.write_event(Event::End(e)).ok()?;
            }
            other => w.write_event(other).ok()?,
        }
    }
    formula.is_none().then(|| w.into_inner())
}

/// Moves the `<conditionalFormatting>` blocks of a sheet: the `sqref` areas follow `map`, the
/// formulas of the rules (`<formula>` and `<cfvo type="formula">`) are rewritten by
/// `m.formula`. A rule whose formulas refer to cells and cannot be rewritten is dropped, a block
/// without rules or without areas goes, and so does a rule whose extended half is in `dead`
/// (see [`crate::x14`]). `Some(None)`: nothing is left.
pub(crate) fn remap_cond_formats(
    xml: &[u8],
    m: &dyn AxisRemap,
    map: Mapper<'_>,
    dead: &FxHashSet<String>,
) -> Option<Option<Vec<u8>>> {
    let mut r = Reader::from_reader(xml);
    let mut w = Writer::new(Vec::with_capacity(xml.len()));
    let mut blk: Option<Block> = None;
    let mut any = false;
    loop {
        let ev = r.read_event().ok()?.into_owned();
        // Outside a block: only the block's own start (or whitespace) may appear.
        let Some(b) = blk.as_mut() else {
            match ev {
                Event::Eof => break,
                Event::Start(e) if e.local_name().as_ref() == b"conditionalFormatting" => {
                    let sq = attr(&e, "sqref").unwrap_or_default();
                    let old = crate::util::parse_sqref(sq.as_bytes());
                    let new: Vec<Rect> = old.iter().filter_map(|x| map(*x)).collect();
                    let shift = reanchor(&old, m, map);
                    let open = if new == old {
                        e.into_owned()
                    } else {
                        let t: Vec<String> = new.iter().map(|x| x.to_a1()).collect();
                        with_attr(&e, "sqref", &t.join(" "))
                    };
                    blk = Some(Block {
                        open,
                        shift: shift.unwrap_or((0, 0)),
                        dead: new.is_empty(),
                        body: Vec::new(),
                        rules: 0,
                        rule: None,
                    });
                }
                Event::Text(t) if t.iter().all(u8::is_ascii_whitespace) => {}
                _ => return None,
            }
            continue;
        };
        // Inside a block.
        if let Some(rule) = b.rule.as_mut() {
            match &ev {
                Event::Eof => return None,
                Event::Start(e) if e.local_name().as_ref() == b"formula" => {
                    rule.formula = Some(String::new());
                    rule.events.push(ev);
                }
                Event::Text(t) if rule.formula.is_some() => match t.unescape() {
                    Ok(s) => rule.formula.as_mut()?.push_str(&s),
                    Err(_) => rule.bad = true,
                },
                Event::End(e) if e.local_name().as_ref() == b"formula" => {
                    if let Some(t) = rule.formula.take() {
                        match edit_formula(&t, b.shift, m) {
                            Some(n) => {
                                let esc = escape(n.as_str()).into_owned();
                                rule.events.push(Event::Text(BytesText::from_escaped(esc)));
                            }
                            None => rule.bad = true,
                        }
                    }
                    rule.events.push(ev);
                }
                Event::Start(e) | Event::Empty(e)
                    if e.local_name().as_ref() == b"cfvo"
                        && attr(e, "type").as_deref() == Some("formula") =>
                {
                    let val = attr(e, "val").unwrap_or_default();
                    let n = match edit_formula(&val, b.shift, m) {
                        Some(n) => n,
                        None => {
                            rule.bad = true;
                            val
                        }
                    };
                    let e2 = with_attr(e, "val", &n);
                    rule.events.push(match &ev {
                        Event::Start(_) => Event::Start(e2),
                        _ => Event::Empty(e2),
                    });
                }
                Event::End(e) if e.local_name().as_ref() == b"cfRule" => {
                    rule.events.push(ev);
                    let done = b.rule.take()?;
                    let orphan = !dead.is_empty() && done.link().is_some_and(|l| dead.contains(&l));
                    if !done.bad && !orphan {
                        b.rules += 1;
                        b.body.extend(done.events);
                    }
                }
                _ => rule.events.push(ev),
            }
            continue;
        }
        match ev {
            Event::Eof => return None,
            Event::Start(e) if e.local_name().as_ref() == b"cfRule" => {
                b.rule = Some(Rule {
                    events: vec![Event::Start(e)],
                    bad: false,
                    formula: None,
                });
            }
            Event::Empty(e) if e.local_name().as_ref() == b"cfRule" => {
                b.rules += 1;
                b.body.push(Event::Empty(e));
            }
            Event::End(e) if e.local_name().as_ref() == b"conditionalFormatting" => {
                let b = blk.take()?;
                if !b.dead && b.rules > 0 {
                    any = true;
                    w.write_event(Event::Start(b.open)).ok()?;
                    for e in b.body {
                        w.write_event(e).ok()?;
                    }
                    w.write_event(Event::End(e)).ok()?;
                }
            }
            Event::Text(t) if t.iter().all(u8::is_ascii_whitespace) => {}
            _ => return None,
        }
    }
    if blk.is_some() {
        return None;
    }
    Some(any.then(|| w.into_inner()))
}
