use std::collections::{HashMap, HashSet};
use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId};

use crate::document::ColorRgba;
use crate::geometry::{
    Affine2D, PageBoxSpec, PagePoint, PageRotation, PageViewportTransform, PdfPoint, QuadPt,
    RectPt, ScreenPoint,
};
use crate::{PdfCoreError, Result};

use super::graphics_state::{GraphicsState, TextMatrices};
use super::provenance::{FormInvocation, SourceGlyph};
use super::xobjects::{
    get_inherited_page_attr, get_inherited_resources, get_page_content_stream_ids, obj_as_f64,
    parse_fonts_from_resources, resolve_dict, resolve_obj, resolve_page_object_id, PdfFontInfo,
    MAX_FORM_RECURSION_DEPTH,
};

#[derive(Debug, Clone)]
pub struct RasterImagePlacement {
    pub xobject_id: ObjectId,
    pub stream_id: ObjectId,
    pub page_bounds: RectPt,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub ctm_user: Affine2D,
    pub draw_sequence: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct VectorBarrierLine {
    pub p0: PagePoint,
    pub p1: PagePoint,
}

#[derive(Debug, Clone)]
pub struct InterpretedPage {
    pub page_index: u32,
    pub page_id: ObjectId,
    pub box_spec: PageBoxSpec,
    pub page_width_pt: f64,
    pub page_height_pt: f64,
    pub glyphs: Vec<SourceGlyph>,
    pub images: Vec<RasterImagePlacement>,
    pub barrier_lines: Vec<VectorBarrierLine>,
}

fn parse_rect_array(doc: &Document, obj: &Object) -> Option<RectPt> {
    let Object::Array(arr) = resolve_obj(doc, obj) else {
        return None;
    };
    if arr.len() < 4 {
        return None;
    }
    Some(RectPt::new(
        obj_as_f64(resolve_obj(doc, &arr[0]))?,
        obj_as_f64(resolve_obj(doc, &arr[1]))?,
        obj_as_f64(resolve_obj(doc, &arr[2]))?,
        obj_as_f64(resolve_obj(doc, &arr[3]))?,
    ))
}

pub fn extract_page_box_spec(doc: &Document, page_id: ObjectId) -> PageBoxSpec {
    let media_box = get_inherited_page_attr(doc, page_id, b"MediaBox")
        .and_then(|o| parse_rect_array(doc, o))
        .unwrap_or_else(|| RectPt::new(0.0, 0.0, 595.0, 842.0));
    let crop_box = get_inherited_page_attr(doc, page_id, b"CropBox")
        .and_then(|o| parse_rect_array(doc, o));
    let rotation = get_inherited_page_attr(doc, page_id, b"Rotate")
        .and_then(|o| o.as_i64().ok())
        .map(|d| PageRotation::from_degrees(d as i32))
        .unwrap_or(PageRotation::Deg0);
    let user_unit = doc
        .get_dictionary(page_id)
        .ok()
        .and_then(|d| d.get(b"UserUnit").ok())
        .and_then(|o| obj_as_f64(resolve_obj(doc, o)))
        .unwrap_or(1.0)
        .max(1e-4);

    PageBoxSpec {
        media_box,
        crop_box,
        rotation,
        user_unit,
    }
}

struct InterpreterCtx<'a> {
    doc: &'a Document,
    viewport: PageViewportTransform,
    current_top_stream_slot: usize,
    next_glyph_uid: u64,
    next_draw_seq: u64,
    glyphs: Vec<SourceGlyph>,
    images: Vec<RasterImagePlacement>,
    barrier_lines: Vec<VectorBarrierLine>,
    active_forms: HashSet<ObjectId>,
    /// ISO 32000-1 §14.9.4 `/ActualText` marked-content stack:
    /// `None` = non-ActualText BMC/BDC; `Some(Some(s))` = emit `s` on first glyph; `Some(None)` = continuation glyphs emit `""`.
    actual_text_stack: Vec<Option<Option<String>>>,
}

fn decode_pdf_actual_text_string(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let mut units = Vec::with_capacity((bytes.len() - 2) / 2);
        let mut i = 2;
        while i + 1 < bytes.len() {
            units.push(((bytes[i] as u16) << 8) | (bytes[i + 1] as u16));
            i += 2;
        }
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).to_string()
    }
}

impl<'a> InterpreterCtx<'a> {
    #[allow(clippy::too_many_arguments)]
    fn interpret_stream_ops(
        &mut self,
        stream_id: ObjectId,
        ops: &[Operation],
        resources: &Dictionary,
        gs: &mut GraphicsState,
        gs_stack: &mut Vec<GraphicsState>,
        mut text_matrices: &mut TextMatrices,
        invocation_path: &[FormInvocation],
        depth: usize,
    ) {
        let fonts = parse_fonts_from_resources(self.doc, resources);
        let mut current_subpath: Vec<(f64, f64)> = Vec::new();
        let mut pending_segments: Vec<((f64, f64), (f64, f64))> = Vec::new();

        for (op_idx, op) in ops.iter().enumerate() {
            match op.operator.as_str() {
                "q" => gs_stack.push(gs.clone()),
                "Q" => {
                    if let Some(prev) = gs_stack.pop() {
                        *gs = prev;
                    }
                }
                "cm" if op.operands.len() == 6 => {
                    let nums: Vec<f64> = op.operands.iter().filter_map(obj_as_f64).collect();
                    if nums.len() == 6 {
                        let m = Affine2D::new(nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]);
                        gs.ctm = m.then(gs.ctm);
                    }
                }
                "gs" if !op.operands.is_empty() => {
                    if let Ok(gs_name) = op.operands[0].as_name() {
                        if let Ok(ext_obj) = resources.get(b"ExtGState") {
                            if let Some(ext_dict) = resolve_dict(self.doc, ext_obj) {
                                if let Ok(state_obj) = ext_dict.get(gs_name) {
                                    if let Some(sd) = resolve_dict(self.doc, state_obj) {
                                        if let Some(ca) = sd.get(b"ca").ok().and_then(obj_as_f64) {
                                            gs.fill_alpha = ca as f32;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                "g" if op.operands.len() == 1 => {
                    if let Some(v) = obj_as_f64(&op.operands[0]) {
                        let c = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                        gs.fill_color = ColorRgba::rgb(c, c, c);
                    }
                }
                "rg" if op.operands.len() == 3 => {
                    let rgb: Vec<u8> = op
                        .operands
                        .iter()
                        .filter_map(obj_as_f64)
                        .map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
                        .collect();
                    if rgb.len() == 3 {
                        gs.fill_color = ColorRgba::rgb(rgb[0], rgb[1], rgb[2]);
                    }
                }
                "k" if op.operands.len() == 4 => {
                    let cmyk: Vec<f64> = op.operands.iter().filter_map(obj_as_f64).collect();
                    if cmyk.len() == 4 {
                        let r = ((1.0 - cmyk[0]) * (1.0 - cmyk[3]) * 255.0).round() as u8;
                        let g = ((1.0 - cmyk[1]) * (1.0 - cmyk[3]) * 255.0).round() as u8;
                        let b = ((1.0 - cmyk[2]) * (1.0 - cmyk[3]) * 255.0).round() as u8;
                        gs.fill_color = ColorRgba::rgb(r, g, b);
                    }
                }
                // Vector path tracking for table cell barriers
                "m" if op.operands.len() == 2 => {
                    if let (Some(x), Some(y)) =
                        (obj_as_f64(&op.operands[0]), obj_as_f64(&op.operands[1]))
                    {
                        current_subpath.clear();
                        current_subpath.push((x, y));
                    }
                }
                "l" if op.operands.len() == 2 => {
                    if let (Some(x), Some(y)) =
                        (obj_as_f64(&op.operands[0]), obj_as_f64(&op.operands[1]))
                    {
                        if let Some(&last) = current_subpath.last() {
                            pending_segments.push((last, (x, y)));
                        }
                        current_subpath.push((x, y));
                    }
                }
                "re" if op.operands.len() == 4 => {
                    let v: Vec<f64> = op.operands.iter().filter_map(obj_as_f64).collect();
                    if v.len() == 4 {
                        let (x, y, w, h) = (v[0], v[1], v[2], v[3]);
                        pending_segments.push(((x, y), (x + w, y)));
                        pending_segments.push(((x + w, y), (x + w, y + h)));
                        pending_segments.push(((x + w, y + h), (x, y + h)));
                        pending_segments.push(((x, y + h), (x, y)));
                    }
                }
                "S" | "s" | "B" | "B*" | "b" | "b*" => {
                    for (a, b) in pending_segments.drain(..) {
                        let (ax, ay) = gs.ctm.apply(a.0, a.1);
                        let (bx, by) = gs.ctm.apply(b.0, b.1);
                        let p0 = self.viewport.pdf_to_page(PdfPoint::new(ax, ay));
                        let p1 = self.viewport.pdf_to_page(PdfPoint::new(bx, by));
                        let len = ((p1.x - p0.x).hypot(p1.y - p0.y)).abs();
                        if len >= 18.0 {
                            self.barrier_lines.push(VectorBarrierLine { p0, p1 });
                        }
                    }
                    current_subpath.clear();
                }
                "f" | "F" | "f*" | "n" => {
                    pending_segments.clear();
                    current_subpath.clear();
                }
                "W" | "W*" => {
                    gs.has_clip = true;
                }
                "BMC" => {
                    self.actual_text_stack.push(None);
                }
                "BDC" => {
                    let actual = op
                        .operands
                        .get(1)
                        .and_then(|o| resolve_dict(self.doc, o))
                        .and_then(|d| d.get(b"ActualText").ok())
                        .and_then(|o| resolve_obj(self.doc, o).as_str().ok())
                        .map(decode_pdf_actual_text_string);
                    self.actual_text_stack.push(actual.map(Some));
                }
                "EMC" => {
                    self.actual_text_stack.pop();
                }
                // Text State & Matrix Operators
                "BT" => text_matrices.reset(),
                "ET" => {}
                "Tf" if op.operands.len() == 2 => {
                    if let Ok(fname) = op.operands[0].as_name() {
                        gs.text.font_resource = fname.to_vec();
                    }
                    if let Some(sz) = obj_as_f64(&op.operands[1]) {
                        gs.text.font_size = sz;
                    }
                }
                "Tc" if op.operands.len() == 1 => {
                    if let Some(v) = obj_as_f64(&op.operands[0]) {
                        gs.text.char_space = v;
                    }
                }
                "Tw" if op.operands.len() == 1 => {
                    if let Some(v) = obj_as_f64(&op.operands[0]) {
                        gs.text.word_space = v;
                    }
                }
                "Tz" if op.operands.len() == 1 => {
                    if let Some(v) = obj_as_f64(&op.operands[0]) {
                        gs.text.horiz_scale = v;
                    }
                }
                "TL" if op.operands.len() == 1 => {
                    if let Some(v) = obj_as_f64(&op.operands[0]) {
                        gs.text.leading = v;
                    }
                }
                "Tr" if op.operands.len() == 1 => {
                    if let Ok(v) = op.operands[0].as_i64() {
                        gs.text.render_mode = v as i32;
                    }
                }
                "Ts" if op.operands.len() == 1 => {
                    if let Some(v) = obj_as_f64(&op.operands[0]) {
                        gs.text.rise = v;
                    }
                }
                "Tm" if op.operands.len() == 6 => {
                    let v: Vec<f64> = op.operands.iter().filter_map(obj_as_f64).collect();
                    if v.len() == 6 {
                        text_matrices.set_tm(Affine2D::new(v[0], v[1], v[2], v[3], v[4], v[5]));
                    }
                }
                "Td" if op.operands.len() == 2 => {
                    if let (Some(tx), Some(ty)) =
                        (obj_as_f64(&op.operands[0]), obj_as_f64(&op.operands[1]))
                    {
                        text_matrices.move_line(tx, ty);
                    }
                }
                "TD" if op.operands.len() == 2 => {
                    if let (Some(tx), Some(ty)) =
                        (obj_as_f64(&op.operands[0]), obj_as_f64(&op.operands[1]))
                    {
                        gs.text.leading = -ty;
                        text_matrices.move_line(tx, ty);
                    }
                }
                "T*" => {
                    text_matrices.move_line(0.0, -gs.text.leading);
                }
                "Tj" if op.operands.len() == 1 => {
                    if let Ok(bytes) = op.operands[0].as_str() {
                        self.record_shown_string(
                            bytes,
                            stream_id,
                            invocation_path,
                            op_idx,
                            0,
                            gs,
                            &mut text_matrices,
                            &fonts,
                        );
                    }
                }
                "'" if op.operands.len() == 1 => {
                    text_matrices.move_line(0.0, -gs.text.leading);
                    if let Ok(bytes) = op.operands[0].as_str() {
                        self.record_shown_string(
                            bytes,
                            stream_id,
                            invocation_path,
                            op_idx,
                            0,
                            gs,
                            &mut text_matrices,
                            &fonts,
                        );
                    }
                }
                "\"" if op.operands.len() == 3 => {
                    if let (Some(aw), Some(ac)) =
                        (obj_as_f64(&op.operands[0]), obj_as_f64(&op.operands[1]))
                    {
                        gs.text.word_space = aw;
                        gs.text.char_space = ac;
                    }
                    text_matrices.move_line(0.0, -gs.text.leading);
                    if let Ok(bytes) = op.operands[2].as_str() {
                        self.record_shown_string(
                            bytes,
                            stream_id,
                            invocation_path,
                            op_idx,
                            0,
                            gs,
                            &mut text_matrices,
                            &fonts,
                        );
                    }
                }
                "TJ" if op.operands.len() == 1 => {
                    if let Object::Array(items) = &op.operands[0] {
                        for (item_idx, item) in items.iter().enumerate() {
                            if let Ok(bytes) = item.as_str() {
                                self.record_shown_string(
                                    bytes,
                                    stream_id,
                                    invocation_path,
                                    op_idx,
                                    item_idx,
                                    gs,
                                    &mut text_matrices,
                                    &fonts,
                                );
                            } else if let Some(adj) = obj_as_f64(item) {
                                let shift = (-adj / 1000.0)
                                    * gs.text.font_size
                                    * (gs.text.horiz_scale / 100.0);
                                text_matrices.advance_glyph(shift);
                            }
                        }
                    }
                }
                "Do" if op.operands.len() == 1 => {
                    if let Ok(xname) = op.operands[0].as_name() {
                        self.handle_xobject_do(
                            xname,
                            stream_id,
                            op_idx,
                            resources,
                            gs,
                            invocation_path,
                            depth,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_shown_string(
        &mut self,
        bytes: &[u8],
        stream_id: ObjectId,
        invocation_path: &[FormInvocation],
        op_idx: usize,
        tj_item_idx: usize,
        gs: &GraphicsState,
        text_matrices: &mut TextMatrices,
        fonts: &HashMap<Vec<u8>, PdfFontInfo>,
    ) {
        let default_font = PdfFontInfo::default();
        let font = fonts.get(&gs.text.font_resource).unwrap_or(&default_font);
        let decoded = font.decode_bytes(bytes);

        let mut byte_cursor = 0usize;
        for (raw_code, code_num, raw_unicode) in decoded {
            let code_len = raw_code.len();
            let (w0, glyph_width_exact) = font.glyph_width_thousandths(code_num, &raw_unicode);
            let (unicode, unicode_verified) =
                if let Some(Some(slot)) = self.actual_text_stack.last_mut() {
                    (slot.take().unwrap_or_default(), true)
                } else {
                    (raw_unicode, font.has_verified_unicode_for_code(code_num))
                };
            let is_space = raw_code.as_slice() == b" ";
            let tx = ((w0 / 1000.0) * gs.text.font_size
                + gs.text.char_space
                + if is_space { gs.text.word_space } else { 0.0 })
                * (gs.text.horiz_scale / 100.0);

            let user_tm = text_matrices.tm.then(gs.ctm);
            let pdf_to_page = self.viewport.pdf_to_page_matrix();
            let glyph_to_page = user_tm.then(pdf_to_page);

            // Estimate effective glyph box in text space before user_tm:
            // Baseline y=rise, descent=-0.22*fs, ascent=+0.82*fs, width=tx
            let fs = gs.text.font_size;
            let local_rect = RectPt::new(
                0.0,
                gs.text.rise - 0.22 * fs,
                tx.max(0.15 * fs.abs()),
                gs.text.rise + 0.82 * fs,
            );
            let page_quad = QuadPt::from_rect(local_rect, glyph_to_page);

            // Effective page-space font height
            let (ux0, uy0) = glyph_to_page.apply(0.0, 0.0);
            let (ux1, uy1) = glyph_to_page.apply(0.0, fs);
            let eff_size_pt = ((ux1 - ux0).hypot(uy1 - uy0)).max(1.0);

            let uid = self.next_glyph_uid;
            self.next_glyph_uid += 1;
            let seq = self.next_draw_seq;
            self.next_draw_seq += 1;

            self.glyphs.push(SourceGlyph {
                glyph_uid: uid,
                top_stream_slot: self.current_top_stream_slot,
                stream_id,
                invocation_path: invocation_path.to_vec(),
                operator_index: op_idx,
                tj_item_index: tj_item_idx,
                char_offset_in_item: byte_cursor,
                raw_code,
                unicode,
                font_resource_name: gs.text.font_resource.clone(),
                font_postscript: font.postscript_name.clone(),
                font_size_pt: (eff_size_pt * 100.0).round() / 100.0,
                horiz_scale_pct: gs.text.horiz_scale,
                raw_font_size: gs.text.font_size,
                color: gs.fill_color,
                bold: font.bold,
                italic: font.italic,
                render_mode: gs.text.render_mode,
                fill_alpha: gs.fill_alpha,
                text_matrix_user: user_tm,
                stream_ctm: gs.ctm,
                advance_text_space: tx,
                has_authoritative_advance: glyph_width_exact,
                has_verified_unicode: unicode_verified,
                page_quad,
                draw_sequence: seq,
            });

            byte_cursor += code_len;
            text_matrices.advance_glyph(tx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_xobject_do(
        &mut self,
        xname: &[u8],
        parent_stream_id: ObjectId,
        do_op_idx: usize,
        resources: &Dictionary,
        gs: &GraphicsState,
        invocation_path: &[FormInvocation],
        depth: usize,
    ) {
        if depth >= MAX_FORM_RECURSION_DEPTH {
            return;
        }
        let Ok(xobj_entry) = resources.get(b"XObject") else {
            return;
        };
        let Some(xobj_dict) = resolve_dict(self.doc, xobj_entry) else {
            return;
        };
        let Ok(target_ref) = xobj_dict.get(xname).and_then(|o| o.as_reference()) else {
            return;
        };
        let Ok(stream) = self.doc.get_object(target_ref).and_then(|o| o.as_stream()) else {
            return;
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|o| o.as_name().ok())
            .unwrap_or(b"");

        if subtype == b"Image" {
            let pw = stream
                .dict
                .get(b"Width")
                .ok()
                .and_then(|o| resolve_obj(self.doc, o).as_i64().ok())
                .unwrap_or(1) as u32;
            let ph = stream
                .dict
                .get(b"Height")
                .ok()
                .and_then(|o| resolve_obj(self.doc, o).as_i64().ok())
                .unwrap_or(1) as u32;
            let to_page = gs.ctm.then(self.viewport.pdf_to_page_matrix());
            let bounds = QuadPt::from_rect(RectPt::new(0.0, 0.0, 1.0, 1.0), to_page).bounding_rect();
            let seq = self.next_draw_seq;
            self.next_draw_seq += 1;
            self.images.push(RasterImagePlacement {
                xobject_id: target_ref,
                stream_id: parent_stream_id,
                page_bounds: bounds,
                pixel_width: pw,
                pixel_height: ph,
                ctm_user: gs.ctm,
                draw_sequence: seq,
            });
        } else if subtype == b"Form" && !self.active_forms.contains(&target_ref) {
            self.active_forms.insert(target_ref);
            let mut sub_gs = gs.clone();
            if let Ok(mat_obj) = stream.dict.get(b"Matrix") {
                if let Object::Array(arr) = resolve_obj(self.doc, mat_obj) {
                    let nums: Vec<f64> = arr
                        .iter()
                        .filter_map(|o| obj_as_f64(resolve_obj(self.doc, o)))
                        .collect();
                    if nums.len() == 6 {
                        let fm = Affine2D::new(nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]);
                        sub_gs.ctm = fm.then(sub_gs.ctm);
                    }
                }
            }
            let form_res = stream
                .dict
                .get(b"Resources")
                .ok()
                .and_then(|o| resolve_dict(self.doc, o))
                .cloned()
                .unwrap_or_else(|| resources.clone());

            let bytes = stream
                .decompressed_content()
                .unwrap_or_else(|_| stream.content.clone());
            if let Ok(decoded) = Content::decode(&bytes) {
                let mut next_path = invocation_path.to_vec();
                next_path.push(FormInvocation {
                    xobject_name: xname.to_vec(),
                    form_id: target_ref,
                    parent_stream_id,
                    do_operator_index: do_op_idx,
                });
                let mut sub_stack = Vec::new();
                let mut sub_tm = TextMatrices::default();
                self.interpret_stream_ops(
                    target_ref,
                    &decoded.operations,
                    &form_res,
                    &mut sub_gs,
                    &mut sub_stack,
                    &mut sub_tm,
                    &next_path,
                    depth + 1,
                );
            }
            self.active_forms.remove(&target_ref);
        }
    }
}

pub fn interpret_page(doc: &Document, page_index: u32) -> Result<InterpretedPage> {
    let page_id = resolve_page_object_id(doc, page_index)?;
    interpret_page_with_id(doc, page_index, page_id)
}

/// Interprets `page_index` using an already-resolved `ObjectId` so multi-page document opening
/// enumerates `doc.get_pages()` once in O(N) instead of O(N^2) (fixes M8).
pub fn interpret_page_with_id(
    doc: &Document,
    page_index: u32,
    page_id: ObjectId,
) -> Result<InterpretedPage> {
    let box_spec = extract_page_box_spec(doc, page_id);
    let viewport = PageViewportTransform {
        spec: box_spec,
        page_origin_screen: ScreenPoint::new(0.0, 0.0),
        zoom: 1.0,
        pixels_per_point: 1.0,
    };
    let (page_width_pt, page_height_pt) = viewport.page_dimensions_pt();
    let resources = get_inherited_resources(doc, page_id);
    let stream_ids = get_page_content_stream_ids(doc, page_id);

    let mut ctx = InterpreterCtx {
        doc,
        viewport,
        current_top_stream_slot: 0,
        next_glyph_uid: 1,
        next_draw_seq: 1,
        glyphs: Vec::new(),
        images: Vec::new(),
        barrier_lines: Vec::new(),
        active_forms: HashSet::new(),
        actual_text_stack: Vec::new(),
    };

    let mut gs = GraphicsState::default();
    let mut gs_stack = Vec::new();
    let mut page_text_matrices = TextMatrices::default();
    for (top_slot, sid) in stream_ids.into_iter().enumerate() {
        ctx.current_top_stream_slot = top_slot;
        let stream = doc
            .get_object(sid)
            .and_then(|o| o.as_stream())
            .map_err(|e| PdfCoreError::Parse(format!("Invalid content stream {sid:?}: {e}")))?;
        let raw = stream
            .decompressed_content()
            .unwrap_or_else(|_| stream.content.clone());
        let decoded = Content::decode(&raw)
            .map_err(|e| PdfCoreError::Parse(format!("Failed decoding stream {sid:?}: {e}")))?;
        ctx.interpret_stream_ops(
            sid,
            &decoded.operations,
            &resources,
            &mut gs,
            &mut gs_stack,
            &mut page_text_matrices,
            &[],
            0,
        );
    }

    Ok(InterpretedPage {
        page_index,
        page_id,
        box_spec,
        page_width_pt,
        page_height_pt,
        glyphs: ctx.glyphs,
        images: ctx.images,
        barrier_lines: ctx.barrier_lines,
    })
}
