use std::ops::Range;

use crate::document::ColorRgba;
use crate::geometry::RectPt;

use super::caret::CaretStop;
use super::font_match::FontFaceKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParagraphLayoutMode {
    OriginalPreserved,
    EditedReflow,
}

#[derive(Debug, Clone)]
pub struct PositionedGlyph {
    pub face_key: FontFaceKey,
    pub original_gid: u16,
    pub cluster_byte_range: Range<usize>,
    pub unicode_cluster: String,
    pub x_pt: f64,
    pub baseline_y_pt: f64,
    pub x_offset_pt: f64,
    pub y_offset_pt: f64,
    pub advance_pt: f64,
    pub font_size_pt: f64,
    pub color: ColorRgba,
    pub synthetic_bold: bool,
    pub synthetic_italic: bool,
    pub line_index: usize,
}

#[derive(Debug, Clone)]
pub struct TextCluster {
    pub byte_range: Range<usize>,
    pub text: String,
    pub line_index: usize,
    pub x0_pt: f64,
    pub x1_pt: f64,
    pub top_y_pt: f64,
    pub bottom_y_pt: f64,
    pub is_hard_newline: bool,
}

#[derive(Debug, Clone)]
pub struct LineLayout {
    pub line_index: usize,
    pub byte_range: Range<usize>,
    pub baseline_y_pt: f64,
    pub top_y_pt: f64,
    pub bottom_y_pt: f64,
    pub width_pt: f64,
    pub ended_with_hard_break: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverflowInfo {
    pub hidden_line_count: usize,
    pub required_height_pt: f64,
}

#[derive(Debug, Clone)]
pub struct ParagraphLayout {
    pub mode: ParagraphLayoutMode,
    pub plain_text: String,
    pub bounds_local: RectPt,
    pub lines: Vec<LineLayout>,
    pub glyphs: Vec<PositionedGlyph>,
    pub clusters: Vec<TextCluster>,
    pub carets: Vec<CaretStop>,
    pub overflow: Option<OverflowInfo>,
}
