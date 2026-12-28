use std::sync::Arc;

pub type StyleId = u32;

/// In a cell for a writer: the default format, although the row or column of the (empty) cell has
/// another one. 0 leaves an empty cell out, which gives it the format of its row or column.
pub const OWN_DEFAULT: StyleId = StyleId::MAX;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum HAlign {
    #[default]
    General,
    Left,
    Center,
    Right,
}

/// Vertical alignment (XLSX `alignment/@vertical`; Excel's default is bottom).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum VAlign {
    Top,
    Center,
    #[default]
    Bottom,
}

/// Font underline.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Underline {
    #[default]
    None,
    Single,
    Double,
}

/// Border line style (XLSX `border/*/@style`, the common subset).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum BorderStyle {
    #[default]
    None,
    Thin,
    Medium,
    Thick,
    Dashed,
    Dotted,
    Double,
    Hair,
}

/// One cell edge: a style and a colour (`None` = automatic, black).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Border {
    pub style: BorderStyle,
    pub color: Option<[u8; 3]>,
}

impl Border {
    pub fn new(style: BorderStyle, color: Option<[u8; 3]>) -> Border {
        Border { style, color }
    }
    pub fn is_none(&self) -> bool {
        self.style == BorderStyle::None
    }
}

/// The four cell edges.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Borders {
    pub left: Border,
    pub right: Border,
    pub top: Border,
    pub bottom: Border,
}

impl Borders {
    pub fn is_none(&self) -> bool {
        self.left.is_none() && self.right.is_none() && self.top.is_none() && self.bottom.is_none()
    }
}

/// Default font size in half-points (11 pt), what `CellXf::font_size == 0` means.
pub const DEFAULT_FONT_HALF_PTS: u16 = 22;

/// One cell format (an XLSX `cellXfs` entry, deduplicated).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellXf {
    /// Built-in id (<164, resolved by vg_numfmt::Format::builtin) or a key of `custom_numfmts`.
    pub numfmt_id: u32,
    pub bold: bool,
    pub italic: bool,
    pub halign: HAlign,
    pub wrap: bool,
    pub font_color: Option<[u8; 3]>,
    pub fill: Option<[u8; 3]>,
    pub underline: Underline,
    pub strike: bool,
    /// Font size in half-points (22 = 11 pt); 0 = the default size.
    pub font_size: u16,
    /// Font family; `None` = the default font.
    pub font_name: Option<Arc<str>>,
    pub borders: Borders,
    pub valign: VAlign,
    /// Indent level (XLSX `alignment/@indent`), 0 = none.
    pub indent: u8,
    /// What the format has in its XLSX file that the fields above cannot say.
    pub kept: Option<Arc<KeptXf>>,
}

/// The parts of an XLSX cell format that [`CellXf`] shows only roughly, or not at all. They are
/// written back as they were read. A part that stands for a field of `CellXf` holds the value
/// that field was given, and counts only while the field still has it: a colour the user changes
/// replaces the theme colour of the file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct KeptXf {
    /// The attributes of the font's `<color>` (a theme or palette colour, a tint).
    pub font_color: Option<(Option<[u8; 3]>, Arc<str>)>,
    /// Superscript or subscript, outline, shadow, and the underline of accounting formats.
    pub font_effects: FontEffects,
    /// The `<fill>` element (theme colours, patterns, gradients).
    pub fill: Option<(Option<[u8; 3]>, Arc<str>)>,
    /// The left, right, top and bottom edge.
    pub edges: [Option<KeptEdge>; 4],
    pub diagonal: Option<KeptDiagonal>,
    /// `alignment/@horizontal` where [`HAlign`] has no such value.
    pub halign: Option<(HAlign, &'static str)>,
    /// `alignment/@vertical` where [`VAlign`] has no such value.
    pub valign: Option<(VAlign, &'static str)>,
    /// `alignment/@textRotation`, 0 = none.
    pub rotation: u8,
    pub shrink: bool,
    pub justify_last_line: bool,
    /// `alignment/@readingOrder`, 0 = by context.
    pub reading_order: u8,
    /// The cell can be edited on a protected sheet (`protection/@locked` is 0).
    pub unlocked: bool,
    /// The formula is hidden on a protected sheet.
    pub formula_hidden: bool,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontEffects {
    /// `vertAlign/@val`: `superscript` or `subscript`.
    pub vert_align: Option<&'static str>,
    pub outline: bool,
    pub shadow: bool,
    /// The underline spans the cell, not only the text.
    pub accounting_underline: bool,
}

/// An edge whose line style or colour [`Border`] cannot say.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeptEdge {
    pub read_as: Border,
    /// The name of the line style.
    pub style: &'static str,
    /// The attributes of its `<color>`, when they are not those of `read_as.color`.
    pub color: Option<Arc<str>>,
}

/// The diagonal lines of a cell.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeptDiagonal {
    pub up: bool,
    pub down: bool,
    pub style: &'static str,
    /// The attributes of its `<color>`.
    pub color: Option<Arc<str>>,
}

impl CellXf {
    /// Changes `kept` (nothing when there is none), and drops it when nothing is left.
    pub fn edit_kept(&mut self, f: impl FnOnce(&mut KeptXf)) {
        if let Some(k) = &self.kept {
            let mut k = KeptXf::clone(k);
            f(&mut k);
            self.kept = (k != KeptXf::default()).then(|| Arc::new(k));
        }
    }

    /// Font size in points (the default when unset).
    pub fn size_pt(&self) -> f32 {
        let h = if self.font_size == 0 {
            DEFAULT_FONT_HALF_PTS
        } else {
            self.font_size
        };
        h as f32 / 2.0
    }
}

#[derive(Clone, Debug, Default)]
pub struct StyleSheet {
    pub custom_numfmts: Vec<(u32, Arc<str>)>,
    /// Index = StyleId; index 0 is the default style.
    pub xfs: Vec<CellXf>,
    /// The file's default font (font 0) when it is not Calibri 11: family and size in
    /// half-points. What `CellXf::font_name == None` / `font_size == 0` mean when saving.
    pub default_font: Option<(Arc<str>, u16)>,
    /// Formats the document adds while a save is writing (whole-column and whole-row formats
    /// are resolved lazily): ids past `xfs` are looked up here. `None` for a plain sheet.
    pub live: Option<Arc<dyn StyleLookup>>,
    /// The theme part of the XLSX file, which the colours in [`CellXf::kept`] refer to.
    pub theme: Option<Arc<[u8]>>,
    /// Its `<colors>` element: a palette of its own, and the recently used colours.
    pub colors: Option<Arc<[u8]>>,
}

/// Where a writer finds formats that were created after its copy of the style sheet.
pub trait StyleLookup: Send + Sync + std::fmt::Debug {
    /// The format of style `id`, if it exists.
    fn xf(&self, id: StyleId) -> Option<CellXf>;
}

impl StyleSheet {
    pub fn xf(&self, s: StyleId) -> CellXf {
        self.xfs.get(s as usize).cloned().unwrap_or_default()
    }
    pub fn custom_code(&self, id: u32) -> Option<&str> {
        self.custom_numfmts
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, c)| &**c)
    }
}
