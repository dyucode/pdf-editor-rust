use std::collections::BTreeMap;
use std::sync::Arc;

use crate::geometry::{ParagraphGeometry, RectPt};

use super::capability::{BlockEngineKind, EditCapability};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DocumentId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RevisionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorRgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl ColorRgba {
    pub const BLACK: Self = Self::rgb(0, 0, 0);
    pub const WHITE: Self = Self::rgb(255, 255, 255);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlignment {
    Left,
    Center,
    Right,
    Justify,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RichSpan {
    pub text: String,
    pub font_family: String,
    pub font_size_pt: f64,
    pub color: ColorRgba,
    pub bold: bool,
    pub italic: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScanRepairParams {
    pub mask_dilation_px: u8,
    pub scan_realism: f32,
    pub protect_lines: bool,
    pub grain_seed: u64,
    pub stroke_weight_delta: f32,
    pub horiz_scale_pct: f32,
    pub prefer_same_page_glyphs: bool,
}

impl Default for ScanRepairParams {
    fn default() -> Self {
        Self {
            mask_dilation_px: 2,
            scan_realism: 0.65,
            protect_lines: true,
            grain_seed: 20261224,
            stroke_weight_delta: 0.0,
            horiz_scale_pct: 100.0,
            prefer_same_page_glyphs: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynthesizedScanPatch {
    pub for_plain_text: String,
    pub width: u32,
    pub height: u32,
    pub rgba_pixels: Arc<[u8]>,
    pub provider_label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SourceAnchor {
    /// Derived from existing native PDF glyph provenance IDs on `page_index`.
    NativeGlyphs {
        page_index: u32,
        glyph_ids: Vec<u64>,
        original_bounds: RectPt,
        source_font_postscript: String,
        /// Exact local-space `(unicode_cluster, local_rect_pt)` source glyph quads for `OriginalPreserved` caret hit-testing (R2-M10).
        original_char_quads: Vec<(String, RectPt)>,
    },
    /// Derived from an OCR or user marquee region over a scanned/hybrid page.
    ScanRegion {
        page_index: u32,
        original_bounds: RectPt,
        hidden_ocr_glyph_ids: Vec<u64>,
        ocr_confidence: f32,
    },
    /// Net-new block inserted by double-clicking blank page space.
    Inserted { page_index: u32 },
}

impl SourceAnchor {
    pub fn page_index(&self) -> u32 {
        match self {
            Self::NativeGlyphs { page_index, .. }
            | Self::ScanRegion { page_index, .. }
            | Self::Inserted { page_index } => *page_index,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BlockContent {
    Text {
        spans: Vec<RichSpan>,
        line_height_factor: f64,
        alignment: TextAlignment,
        auto_shrink: bool,
    },
    Deleted,
}

impl BlockContent {
    pub fn plain_text(&self) -> String {
        match self {
            Self::Text { spans, .. } => spans.iter().map(|s| s.text.as_str()).collect(),
            Self::Deleted => String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EditableBlock {
    pub id: BlockId,
    pub engine: BlockEngineKind,
    pub capability: EditCapability,
    pub source: SourceAnchor,
    pub original_content: BlockContent,
    pub original_geometry: ParagraphGeometry,
    pub current: BlockContent,
    pub geometry: ParagraphGeometry,
    pub scan_params: ScanRepairParams,
    pub synthesized_patch: Option<SynthesizedScanPatch>,
    pub z_order: u64,
    pub dirty: bool,
    pub version: u64,
}

impl EditableBlock {
    /// Returns the attached AI/synthesized patch ONLY if it still matches `self.current.plain_text()`.
    pub fn active_synthesized_patch(&self) -> Option<&SynthesizedScanPatch> {
        let patch = self.synthesized_patch.as_ref()?;
        if self.current != BlockContent::Deleted && patch.for_plain_text == self.current.plain_text()
        {
            Some(patch)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct RevisionSnapshot {
    pub revision: RevisionId,
    pub blocks: BTreeMap<BlockId, EditableBlock>,
}
