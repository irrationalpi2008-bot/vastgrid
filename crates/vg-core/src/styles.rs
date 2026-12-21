use std::sync::Arc;

pub type StyleId = u32;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum HAlign {
    #[default]
    General,
    Left,
    Center,
    Right,
}

/// One cell format (an XLSX `cellXfs` entry, deduplicated).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CellXf {
    /// Built-in id (<164, resolved by vg_numfmt::Format::builtin) or a key of `custom_numfmts`.
    pub numfmt_id: u32,
    pub bold: bool,
    pub italic: bool,
    pub halign: HAlign,
    pub wrap: bool,
    pub font_color: Option<[u8; 3]>,
    pub fill: Option<[u8; 3]>,
}

#[derive(Clone, Debug, Default)]
pub struct StyleSheet {
    pub custom_numfmts: Vec<(u32, Arc<str>)>,
    /// Index = StyleId; index 0 is the default style.
    pub xfs: Vec<CellXf>,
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
