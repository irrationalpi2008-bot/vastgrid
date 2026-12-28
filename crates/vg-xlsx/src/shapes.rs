//! Pictures and shapes of a worksheet's drawing, carried over next to its charts
//! ([`crate::chart`]): every anchor element is kept as the file has it, with the images it shows
//! and the web links it has. On save only the cells an anchor names are rewritten, and only when
//! its rows or columns moved.
//!
//! An anchor is kept when everything it refers to is carried over with it: images and external
//! links. One that needs more (controls, SmartArt, slicers, ink, text linked to a cell, links
//! to a place in the workbook, macros of other files) is left out and reported.
use crate::chart::{patch_anchor, prefix_for, DrawingAnchor, NS_XDR};
use crate::keep::AxisRemap;
use crate::opc::{Package, Rel};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;
use vg_core::{AnchorMode, ChartAnchor, Col, SpanMap};

/// An image part, shared by everything that shows it.
#[derive(Debug)]
pub(crate) struct KeptMedia {
    /// Extension of the part's name, in lower case, without the dot.
    pub ext: String,
    pub content_type: String,
    pub bytes: Arc<[u8]>,
}

#[derive(Clone, Debug)]
pub(crate) enum RelTarget {
    Media(Arc<KeptMedia>),
    /// The target as written (a URL, a path).
    External(String),
}

/// A relationship of the drawing that a kept object uses.
#[derive(Clone, Debug)]
pub(crate) struct ObjectRel {
    pub id: String,
    pub typ: String,
    pub target: RelTarget,
}

/// One anchor of a drawing that is not a chart.
#[derive(Clone, Debug)]
pub(crate) struct KeptObject {
    /// The anchor element, verbatim.
    raw: Arc<[u8]>,
    /// Where it is in the file; `None` for one placed on the sheet, not on cells.
    file_at: Option<ChartAnchor>,
    /// Where it is now.
    at: Option<ChartAnchor>,
    /// Its place among the anchors of the drawing (what comes later is drawn on top).
    pub order: usize,
    /// Highest `cNvPr id` in it.
    pub max_id: u32,
    /// The relationships it uses.
    rids: Arc<[String]>,
}

impl KeptObject {
    /// The anchor element where it is now.
    pub fn xml(&self) -> Option<Vec<u8>> {
        match &self.at {
            Some(a) if self.at != self.file_at => patch_anchor(&self.raw, a, None),
            _ => Some(self.raw.to_vec()),
        }
    }
}

/// The pictures and shapes of one sheet, in drawing order.
#[derive(Clone, Debug)]
pub struct KeptDrawing {
    /// The drawing's root start tag: the objects' prefixes are declared there.
    pub(crate) root: Arc<[u8]>,
    pub(crate) objects: Vec<KeptObject>,
    rels: Arc<[ObjectRel]>,
    /// The file's theme, whose colours and fonts shapes name.
    pub(crate) theme: Option<Arc<[u8]>>,
}

/// An [`AxisRemap`] as what anchors move by.
struct Spans<'a>(&'a dyn AxisRemap);

impl SpanMap for Spans<'_> {
    fn rows(&self, lo: u64, hi: u64) -> Option<(u64, u64)> {
        let (a, b) = self
            .0
            .rows(u32::try_from(lo).ok()?, u32::try_from(hi).ok()?)?;
        Some((u64::from(a), u64::from(b)))
    }

    fn cols(&self, lo: Col, hi: Col) -> Option<(Col, Col)> {
        self.0.cols(lo, hi)
    }
}

impl KeptDrawing {
    /// Number of pictures and shapes (a group is one).
    pub fn count(&self) -> usize {
        self.objects.len()
    }

    /// Moves the objects with their cells, like charts: one whose cells were all deleted goes.
    /// `None` when none is left.
    pub(crate) fn remap(mut self, m: &dyn AxisRemap, rows: u32, cols: u32) -> Option<KeptDrawing> {
        self.objects.retain_mut(|o| {
            let Some(at) = o.at else { return true };
            let Some(mut new) = at.moved(&Spans(m)) else {
                return false;
            };
            // Pushed over the edge of the grid: they stay at it.
            if at.mode != AnchorMode::Absolute {
                for (p, past) in [(Some(&mut new.from), 0), (new.to.as_mut(), 1)] {
                    let Some(p) = p else { continue };
                    let (r, c) = (rows.saturating_sub(1) + past, cols.saturating_sub(1) + past);
                    if p.row > r {
                        (p.row, p.row_off) = (r, 0);
                    }
                    if p.col > c {
                        (p.col, p.col_off) = (c, 0);
                    }
                }
            }
            o.at = Some(new);
            true
        });
        (!self.objects.is_empty()).then_some(self)
    }

    /// The relationships the objects use.
    pub(crate) fn used_rels(&self) -> Vec<ObjectRel> {
        let used: FxHashSet<&String> = self.objects.iter().flat_map(|o| &*o.rids).collect();
        self.rels
            .iter()
            .filter(|r| used.contains(&r.id))
            .cloned()
            .collect()
    }
}

/// What was found in the drawing of a sheet.
#[derive(Default)]
pub(crate) struct Objects {
    pub kept: Option<KeptDrawing>,
    pub lost_pictures: usize,
    pub lost_shapes: usize,
}

/// Reads the objects of the drawing `xml` other than charts. `media` gives the image part of a
/// name, `room` whether that many more bytes may be kept.
pub(crate) fn read_objects(
    pkg: &mut Package,
    xml: &[u8],
    rels: &[Rel],
    theme: Option<&Arc<[u8]>>,
    media: &mut dyn FnMut(&mut Package, &str) -> Option<Arc<KeptMedia>>,
    room: &mut dyn FnMut(usize) -> bool,
) -> Option<Objects> {
    let d = crate::chart::parse_drawing(xml)?;
    let known = prefix_for(&d.root, NS_XDR).is_some();
    let mut out = Objects::default();
    let mut objects = Vec::new();
    let mut kept_rels: Vec<ObjectRel> = Vec::new();
    let mut have: FxHashSet<String> = FxHashSet::default();
    let by_id: FxHashMap<&str, &Rel> = rels.iter().rev().map(|r| (r.id.as_str(), r)).collect();
    for (order, a) in d.anchors.iter().enumerate() {
        // Charts are read (and, when lost, reported) as such. One grouped with a picture is not
        // kept, and the picture goes with it.
        if let Some(chart) = &a.chart_rid {
            if a.picture && a.rids.iter().any(|r| r != chart) {
                out.lost_pictures += 1;
            }
            continue;
        }
        let object = (|| {
            if !known || !a.plain || (a.anchor.is_none() && !a.absolute) {
                return None;
            }
            let raw = xml.get(a.raw.clone())?;
            let new = object_rels(pkg, a, &by_id, &have, media)?;
            if !room(raw.len()) {
                return None;
            }
            have.extend(new.iter().map(|r| r.id.clone()));
            kept_rels.extend(new);
            Some(KeptObject {
                raw: Arc::from(raw),
                file_at: a.anchor,
                at: a.anchor,
                order,
                max_id: a.max_id,
                rids: Arc::from(a.rids.as_slice()),
            })
        })();
        match object {
            Some(o) => objects.push(o),
            None if a.picture => out.lost_pictures += 1,
            None => out.lost_shapes += 1,
        }
    }
    if !objects.is_empty() {
        out.kept = Some(KeptDrawing {
            root: Arc::from(d.root),
            objects,
            rels: Arc::from(kept_rels),
            theme: theme.cloned(),
        });
    }
    Some(out)
}

/// The relationships of anchor `a` that are not in `have`; `None` when one cannot be kept.
fn object_rels(
    pkg: &mut Package,
    a: &DrawingAnchor,
    rels: &FxHashMap<&str, &Rel>,
    have: &FxHashSet<String>,
    media: &mut dyn FnMut(&mut Package, &str) -> Option<Arc<KeptMedia>>,
) -> Option<Vec<ObjectRel>> {
    let mut new: Vec<ObjectRel> = Vec::new();
    for id in &a.rids {
        // (An anchor lists each id once.)
        if have.contains(id) {
            continue;
        }
        let r = rels.get(id.as_str())?;
        let image = r.is("image") || r.is("hdphoto");
        let target = match r.external {
            true if image || r.is("hyperlink") => RelTarget::External(r.raw_target.clone()),
            false if image => RelTarget::Media(media(pkg, &r.target)?),
            _ => return None,
        };
        new.push(ObjectRel {
            id: r.id.clone(),
            typ: r.typ.clone(),
            target,
        });
    }
    Some(new)
}
