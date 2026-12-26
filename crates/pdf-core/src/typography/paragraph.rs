use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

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
    pub is_cluster_start: bool,
    pub is_cluster_end: bool,
    pub cluster_glyph_count: usize,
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
    pub missing_characters: Vec<char>,
    pub horiz_scale_applied: f64,
}

impl ParagraphLayout {
    /// Builds a genuine `OriginalPreserved` layout directly from original PDF source glyph quads
    /// in local block coordinates so pre-mutation caret hit-testing and selection map onto the
    /// exact source character positions without reflowing (fixes R2-M10).
    pub fn from_original_char_quads(
        bounds_local: RectPt,
        char_quads: &[(String, RectPt)],
    ) -> Option<Self> {
        if char_quads.is_empty() {
            return None;
        }
        let mut plain_text = String::new();
        let mut lines: Vec<LineLayout> = Vec::new();
        let mut clusters: Vec<TextCluster> = Vec::new();
        let mut carets: Vec<CaretStop> = Vec::new();

        let mut cur_line_idx = 0usize;
        let mut line_start_byte = 0usize;
        let mut line_top = char_quads[0].1.y0;
        let mut line_bot = char_quads[0].1.y1.max(line_top + 8.0);
        let mut line_max_x = 0.0f64;

        for (i, (txt, rect)) in char_quads.iter().enumerate() {
            if txt.is_empty() {
                continue;
            }
            let start_b = plain_text.len();
            plain_text.push_str(txt);
            let end_b = plain_text.len();

            if txt == "\n" {
                carets.push(CaretStop {
                    byte_index: start_b,
                    line_index: cur_line_idx,
                    x_pt: rect.x0,
                    top_y_pt: line_top,
                    bottom_y_pt: line_bot,
                });
                lines.push(LineLayout {
                    line_index: cur_line_idx,
                    byte_range: line_start_byte..start_b,
                    baseline_y_pt: line_top + (line_bot - line_top) * 0.80,
                    top_y_pt: line_top,
                    bottom_y_pt: line_bot,
                    width_pt: line_max_x,
                    ended_with_hard_break: true,
                });
                cur_line_idx += 1;
                line_start_byte = end_b;
                if let Some((_, next_r)) = char_quads.get(i + 1) {
                    line_top = next_r.y0;
                    line_bot = next_r.y1.max(line_top + 8.0);
                }
                line_max_x = 0.0;
                continue;
            }

            // Detect soft visual line wrap when Y center jumps downward by > 55% of current line height
            let cur_h = (line_bot - line_top).max(8.0);
            if start_b > line_start_byte && rect.y0 > line_top + cur_h * 0.55 {
                lines.push(LineLayout {
                    line_index: cur_line_idx,
                    byte_range: line_start_byte..start_b,
                    baseline_y_pt: line_top + (line_bot - line_top) * 0.80,
                    top_y_pt: line_top,
                    bottom_y_pt: line_bot,
                    width_pt: line_max_x,
                    ended_with_hard_break: false,
                });
                cur_line_idx += 1;
                line_start_byte = start_b;
                line_top = rect.y0;
                line_bot = rect.y1.max(line_top + 8.0);
                line_max_x = 0.0;
            } else {
                line_top = line_top.min(rect.y0);
                line_bot = line_bot.max(rect.y1);
            }

            line_max_x = line_max_x.max(rect.x1);
            if start_b == line_start_byte {
                carets.push(CaretStop {
                    byte_index: start_b,
                    line_index: cur_line_idx,
                    x_pt: rect.x0,
                    top_y_pt: line_top,
                    bottom_y_pt: line_bot,
                });
            }

            clusters.push(TextCluster {
                byte_range: start_b..end_b,
                text: txt.clone(),
                line_index: cur_line_idx,
                x0_pt: rect.x0,
                x1_pt: rect.x1,
                top_y_pt: rect.y0,
                bottom_y_pt: rect.y1,
                is_hard_newline: false,
            });

            let g_count = txt.graphemes(true).count().max(1);
            let w = (rect.x1 - rect.x0).max(0.0);
            for (gi, (rel_b, g_str)) in txt.grapheme_indices(true).enumerate() {
                let g_end = start_b + rel_b + g_str.len();
                let frac = ((gi + 1) as f64) / (g_count as f64);
                carets.push(CaretStop {
                    byte_index: g_end,
                    line_index: cur_line_idx,
                    x_pt: rect.x0 + w * frac,
                    top_y_pt: rect.y0,
                    bottom_y_pt: rect.y1,
                });
            }
        }

        lines.push(LineLayout {
            line_index: cur_line_idx,
            byte_range: line_start_byte..plain_text.len(),
            baseline_y_pt: line_top + (line_bot - line_top) * 0.80,
            top_y_pt: line_top,
            bottom_y_pt: line_bot,
            width_pt: line_max_x,
            ended_with_hard_break: false,
        });
        if carets.last().map(|c| c.byte_index) != Some(plain_text.len()) {
            carets.push(CaretStop {
                byte_index: plain_text.len(),
                line_index: cur_line_idx,
                x_pt: line_max_x,
                top_y_pt: line_top,
                bottom_y_pt: line_bot,
            });
        }

        Some(Self {
            mode: ParagraphLayoutMode::OriginalPreserved,
            plain_text,
            bounds_local,
            lines,
            glyphs: Vec::new(),
            clusters,
            carets,
            overflow: None,
            missing_characters: Vec::new(),
            horiz_scale_applied: 1.0,
        })
    }
}
