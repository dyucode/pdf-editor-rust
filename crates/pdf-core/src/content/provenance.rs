use lopdf::ObjectId;

use crate::document::ColorRgba;
use crate::geometry::{Affine2D, QuadPt};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormInvocation {
    pub xobject_name: Vec<u8>,
    pub form_id: ObjectId,
    pub parent_stream_id: ObjectId,
    pub do_operator_index: usize,
}

#[derive(Debug, Clone)]
pub struct SourceGlyph {
    pub glyph_uid: u64,
    pub top_stream_slot: usize,
    pub stream_id: ObjectId,
    pub invocation_path: Vec<FormInvocation>,
    pub operator_index: usize,
    pub tj_item_index: usize,
    pub char_offset_in_item: usize,
    pub raw_code: Vec<u8>,
    pub unicode: String,
    pub font_resource_name: Vec<u8>,
    pub font_postscript: String,
    pub font_size_pt: f64,
    pub horiz_scale_pct: f64,
    pub raw_font_size: f64,
    pub color: ColorRgba,
    pub bold: bool,
    pub italic: bool,
    pub render_mode: i32,
    pub fill_alpha: f32,
    pub text_matrix_user: Affine2D,
    pub stream_ctm: Affine2D,
    pub advance_text_space: f64,
    pub has_authoritative_advance: bool,
    pub has_verified_unicode: bool,
    pub page_quad: QuadPt,
    pub draw_sequence: u64,
}

impl SourceGlyph {
    pub fn is_clipping(&self) -> bool {
        (4..=7).contains(&self.render_mode)
    }

    pub fn is_invisible_ocr(&self) -> bool {
        self.render_mode == 3 || self.fill_alpha <= 0.01
    }
}
