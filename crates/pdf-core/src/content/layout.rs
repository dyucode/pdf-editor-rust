use crate::document::{
    BlockContent, BlockEngineKind, BlockId, ColorRgba, EditCapability, EditableBlock, RichSpan,
    ScanRepairParams, SourceAnchor, TextAlignment,
};
use crate::geometry::{ParagraphGeometry, RectPt};

use super::interpreter::{InterpretedPage, RasterImagePlacement, VectorBarrierLine};
use super::provenance::{FormInvocation, SourceGlyph};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutGranularity {
    Paragraph,
    SingleLine,
}

#[derive(Debug, Clone)]
struct AssembledLine {
    glyphs: Vec<SourceGlyph>,
    bounds: RectPt,
    baseline_y: f64,
    font_size_pt: f64,
    font_postscript: String,
    bold: bool,
    is_clipping: bool,
    is_invisible_ocr: bool,
    is_skewed: bool,
    stream_id: lopdf::ObjectId,
    top_stream_slot: usize,
    invocation_path: Vec<FormInvocation>,
}

/// Allows paragraphs/lines split across distinct `/Contents [s1, s2]` streams (`s1 != s2`) to merge
/// naturally, while preventing two separate invocations of the SAME repeated stream (`s1 == s2`, `slot_a != slot_b`)
/// from merging across occurrences (fixes M2 & R2-B3 simultaneously).
fn same_or_distinct_stream_invocation(
    sid_a: lopdf::ObjectId,
    slot_a: usize,
    sid_b: lopdf::ObjectId,
    slot_b: usize,
) -> bool {
    sid_a != sid_b || slot_a == slot_b
}

fn is_cjk_char(c: char) -> bool {
    ('\u{2E80}'..='\u{9FFF}').contains(&c)
        || ('\u{F900}'..='\u{FAFF}').contains(&c)
        || ('\u{FF00}'..='\u{FFEF}').contains(&c)
}

fn strip_subset_tag(ps_name: &str) -> String {
    let bytes = ps_name.as_bytes();
    if bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(|b| b.is_ascii_uppercase()) {
        ps_name[7..].to_string()
    } else {
        ps_name.to_string()
    }
}

fn is_non_horizontal_or_unverified(g: &SourceGlyph) -> bool {
    if !g.has_authoritative_advance || !g.has_verified_unicode {
        return true;
    }
    // Check effective baseline direction `points[0] -> points[1]` in normalized `PagePoint` space:
    // upright horizontal text advances strictly to the right (`dx > 0`) with zero vertical tilt (`|dy| <= 0.05 * dx`).
    let dx = g.page_quad.points[1].x - g.page_quad.points[0].x;
    let dy = g.page_quad.points[1].y - g.page_quad.points[0].y;
    if dx <= 1e-4 || dy.abs() > dx * 0.05 {
        return true;
    }
    // Also verify ascent vector `points[0] -> points[3]` points upward (`dy_up < 0`) without excessive shear
    let ux = g.page_quad.points[3].x - g.page_quad.points[0].x;
    let uy = g.page_quad.points[3].y - g.page_quad.points[0].y;
    uy >= -1e-4 || ux.abs() > uy.abs() * 0.45
}

fn assemble_lines(glyphs: &[SourceGlyph]) -> Vec<AssembledLine> {
    if glyphs.is_empty() {
        return Vec::new();
    }
    // Step 1: Assemble monotonic horizontal runs in draw_sequence order so overlapping foreground
    // stamps/watermarks drawn later at the same Y never interleave letters into underlying body text.
    // R3-B3: Retain ALL physical glyphs (including `g.unicode.is_empty()` continuation glyphs inside
    // `/ActualText` `BDC..EMC` spans) so every physical glyph ID is captured for clean suppression!
    let mut runs: Vec<Vec<SourceGlyph>> = Vec::new();
    for g in glyphs.iter().cloned() {
        let g_non_horiz = is_non_horizontal_or_unverified(&g);
        let placed = if let Some(last_run) = runs.last_mut() {
            let prev = last_run.last().unwrap();
            let prev_non_horiz = is_non_horizontal_or_unverified(prev);
            let compat_slot = same_or_distinct_stream_invocation(
                g.stream_id,
                g.top_stream_slot,
                prev.stream_id,
                prev.top_stream_slot,
            );
            if g.unicode.is_empty() {
                g.render_mode == prev.render_mode
                    && compat_slot
                    && g.invocation_path == prev.invocation_path
            } else if g_non_horiz && prev_non_horiz {
                // Group contiguous rotated run glyphs emitted sequentially
                let dist = (g.page_quad.points[0].x - prev.page_quad.points[0].x)
                    .hypot(g.page_quad.points[0].y - prev.page_quad.points[0].y);
                g.render_mode == prev.render_mode
                    && compat_slot
                    && g.invocation_path == prev.invocation_path
                    && dist <= prev.font_size_pt * 3.0
            } else if !g_non_horiz && !prev_non_horiz {
                let dy = (g.page_quad.points[0].y - prev.page_quad.points[0].y).abs();
                let tol_y = prev.font_size_pt.max(g.font_size_pt) * 0.40;
                let prev_r = prev.page_quad.bounding_rect().x1;
                let gx = g.page_quad.bounding_rect().x0;
                dy <= tol_y
                    && g.render_mode == prev.render_mode
                    && compat_slot
                    && g.invocation_path == prev.invocation_path
                    && gx >= prev_r - prev.font_size_pt * 0.30
                    && (gx - prev_r) <= prev.font_size_pt * 2.8
            } else {
                false
            }
        } else {
            false
        };
        if placed {
            runs.last_mut().unwrap().push(g);
        } else {
            runs.push(vec![g]);
        }
    }

    // Step 2: Sort runs top-to-bottom, left-to-right, and merge non-overlapping horizontal runs on the same baseline
    runs.sort_by(|ra, rb| {
        let ay = ra[0].page_quad.points[0].y;
        let by = rb[0].page_quad.points[0].y;
        let fs = ra[0].font_size_pt.min(rb[0].font_size_pt);
        if (ay - by).abs() <= fs * 0.38 {
            ra[0]
                .page_quad
                .points[0]
                .x
                .total_cmp(&rb[0].page_quad.points[0].x)
                .then_with(|| ra[0].draw_sequence.cmp(&rb[0].draw_sequence))
        } else {
            ay.total_cmp(&by)
        }
    });

    let mut raw_groups: Vec<Vec<SourceGlyph>> = Vec::new();
    for run in runs {
        let run_non_horiz = run.iter().any(is_non_horizontal_or_unverified);
        let ry = run[0].page_quad.points[0].y;
        let rx0 = run[0].page_quad.bounding_rect().x0;
        let placed = if !run_non_horiz {
            if let Some(last_grp) = raw_groups.last_mut() {
                let prev_non_horiz = last_grp.iter().any(is_non_horizontal_or_unverified);
                let prev = last_grp.last().unwrap();
                let py = prev.page_quad.points[0].y;
                let px_right = prev.page_quad.bounding_rect().x1;
                let tol_y = prev.font_size_pt.max(run[0].font_size_pt) * 0.42;
                let h_gap = rx0 - px_right;
                !prev_non_horiz
                    && (ry - py).abs() <= tol_y
                    && run[0].render_mode == prev.render_mode
                    && same_or_distinct_stream_invocation(
                        run[0].stream_id,
                        run[0].top_stream_slot,
                        prev.stream_id,
                        prev.top_stream_slot,
                    )
                    && run[0].invocation_path == prev.invocation_path
                    && h_gap >= -prev.font_size_pt * 0.25
                    && h_gap <= prev.font_size_pt * 2.8
            } else {
                false
            }
        } else {
            false
        };
        if placed {
            raw_groups.last_mut().unwrap().extend(run);
        } else {
            raw_groups.push(run);
        }
    }

    let mut lines = Vec::new();
    for mut grp in raw_groups {
        let is_skewed = grp.iter().any(is_non_horizontal_or_unverified);
        if !is_skewed {
            grp.sort_by(|a, b| a.page_quad.points[0].x.total_cmp(&b.page_quad.points[0].x));
        }
        let mut bounds = grp[0].page_quad.bounding_rect();
        for item in &grp[1..] {
            bounds = bounds.union(&item.page_quad.bounding_rect());
        }
        if grp.iter().all(|g| g.unicode.trim().is_empty()) {
            continue;
        }
        let dom = &grp[0];
        lines.push(AssembledLine {
            baseline_y: dom.page_quad.points[0].y,
            font_size_pt: dom.font_size_pt,
            font_postscript: strip_subset_tag(&dom.font_postscript),
            bold: dom.bold,
            is_clipping: grp.iter().any(|g| g.is_clipping()),
            is_invisible_ocr: grp.iter().all(|g| g.is_invisible_ocr()),
            is_skewed,
            stream_id: dom.stream_id,
            top_stream_slot: dom.top_stream_slot,
            invocation_path: dom.invocation_path.clone(),
            bounds,
            glyphs: grp,
        });
    }
    lines
}

fn barrier_between_lines(a: &AssembledLine, b: &AssembledLine, barriers: &[VectorBarrierLine]) -> bool {
    let top_y = a.bounds.y0.min(b.bounds.y0);
    let bot_y = a.bounds.y1.max(b.bounds.y1);
    let min_x = a.bounds.x0.min(b.bounds.x0);
    let max_x = a.bounds.x1.max(b.bounds.x1);

    for seg in barriers {
        let sy0 = seg.p0.y.min(seg.p1.y);
        let sy1 = seg.p0.y.max(seg.p1.y);
        let sx0 = seg.p0.x.min(seg.p1.x);
        let sx1 = seg.p0.x.max(seg.p1.x);

        // Nearly horizontal rule sitting between line A's baseline/center and line B's baseline/center
        if (sy1 - sy0) <= 3.0 {
            let line_mid_a = 0.5 * (a.bounds.y0 + a.bounds.y1);
            let line_mid_b = 0.5 * (b.bounds.y0 + b.bounds.y1);
            let y_lo = line_mid_a.min(line_mid_b);
            let y_hi = line_mid_a.max(line_mid_b);
            let h_overlap = (sx1.min(max_x) - sx0.max(min_x)).max(0.0);
            if sy0 >= y_lo && sy0 <= y_hi && h_overlap >= 15.0 {
                return true;
            }
        }
        // Nearly vertical column rule separating boxes
        if (sx1 - sx0) <= 3.0 {
            let v_overlap = (sy1.min(bot_y) - sy0.max(top_y)).max(0.0);
            if sx0 > min_x + 4.0 && sx0 < max_x - 4.0 && v_overlap >= 8.0 {
                return true;
            }
        }
    }
    false
}

fn line_plain_text(line: &AssembledLine) -> String {
    let mut s = String::new();
    for (idx, g) in line.glyphs.iter().enumerate() {
        if idx > 0 {
            let prev = &line.glyphs[idx - 1];
            let gap = g.page_quad.bounding_rect().x0 - prev.page_quad.bounding_rect().x1;
            if gap > prev.font_size_pt * 0.25
                && !s.ends_with(' ')
                && !g.unicode.starts_with(' ')
                && !s.chars().last().is_some_and(is_cjk_char)
                && !g.unicode.chars().next().is_some_and(is_cjk_char)
            {
                s.push(' ');
            }
        }
        s.push_str(&g.unicode);
    }
    s
}

fn should_merge_lines(
    group: &[AssembledLine],
    cand: &AssembledLine,
    barriers: &[VectorBarrierLine],
) -> bool {
    let prev = group.last().unwrap();
    if prev.is_clipping != cand.is_clipping
        || prev.is_invisible_ocr != cand.is_invisible_ocr
        || prev.is_skewed != cand.is_skewed
        || !same_or_distinct_stream_invocation(
            prev.stream_id,
            prev.top_stream_slot,
            cand.stream_id,
            cand.top_stream_slot,
        )
        || prev.invocation_path != cand.invocation_path
    {
        return false;
    }
    if (prev.font_size_pt - cand.font_size_pt).abs() > 1.3 || prev.bold != cand.bold {
        return false;
    }

    let prev_h = prev.bounds.height().max(prev.font_size_pt);
    let v_gap = cand.bounds.y0 - prev.bounds.y1;
    if v_gap < -prev_h * 0.40 || v_gap > prev_h * 0.95 {
        return false;
    }

    if barrier_between_lines(prev, cand, barriers) {
        return false;
    }

    let gx0 = group.iter().map(|l| l.bounds.x0).fold(f64::INFINITY, f64::min);
    if (cand.bounds.x0 - gx0).abs() > prev.font_size_pt * 2.7 {
        return false;
    }

    // Do not merge a short single-line heading into a >1.38x wider body paragraph below it
    if group.len() == 1 && cand.bounds.width() > prev.bounds.width() * 1.38 {
        return false;
    }

    let prev_txt = line_plain_text(prev);
    let cand_txt = line_plain_text(cand);
    if group.len() == 1
        && ["一、", "二、", "三、", "四、", "第一条", "第二条", "第三条"]
            .iter()
            .any(|p| prev_txt.trim_start().starts_with(p))
    {
        return false;
    }
    if ["•", "·", "- ", "1.", "2.", "3.", "4.", "一、", "二、", "三、", "第一条", "第二条"]
        .iter()
        .any(|p| cand_txt.trim_start().starts_with(p))
    {
        return false;
    }

    true
}

fn build_rich_spans_and_quads(
    lines: &[AssembledLine],
    block_bounds: RectPt,
) -> (Vec<RichSpan>, Vec<(String, RectPt)>) {
    let mut spans: Vec<RichSpan> = Vec::new();
    let mut char_quads: Vec<(String, RectPt)> = Vec::new();
    let box_w = block_bounds.width();

    let to_local = |r: RectPt| -> RectPt {
        RectPt::new(
            (r.x0 - block_bounds.x0).max(0.0),
            (r.y0 - block_bounds.y0).max(0.0),
            (r.x1 - block_bounds.x0).max(0.0),
            (r.y1 - block_bounds.y0).max(0.0),
        )
    };

    let push_piece = |spans: &mut Vec<RichSpan>,
                      txt: &str,
                      family: &str,
                      size: f64,
                      color: ColorRgba,
                      bold: bool,
                      italic: bool| {
        if txt.is_empty() {
            return;
        }
        if let Some(last) = spans.last_mut() {
            if last.font_family == family
                && (last.font_size_pt - size).abs() < 0.15
                && last.color == color
                && last.bold == bold
                && last.italic == italic
            {
                last.text.push_str(txt);
                return;
            }
        }
        spans.push(RichSpan {
            text: txt.to_string(),
            font_family: family.to_string(),
            font_size_pt: size,
            color,
            bold,
            italic,
        });
    };

    for (line_idx, ln) in lines.iter().enumerate() {
        let mut prev_physical_rect: Option<RectPt> = None;
        let mut prev_fs = ln.font_size_pt;
        for g in &ln.glyphs {
            let fam = strip_subset_tag(&g.font_postscript);
            let g_rect = g.page_quad.bounding_rect();
            if g.unicode.is_empty() {
                // R3-B3: Continuation glyph of an `/ActualText` cluster — extend last char quad without adding text/spaces!
                if let Some((_, last_q)) = char_quads.last_mut() {
                    *last_q = last_q.union(&to_local(g_rect));
                }
                prev_physical_rect =
                    Some(prev_physical_rect.map_or(g_rect, |r| r.union(&g_rect)));
                continue;
            }
            if let Some(prev_rect) = prev_physical_rect {
                let gap = g_rect.x0 - prev_rect.x1;
                let last_cjk = spans
                    .last()
                    .and_then(|s| s.text.chars().last())
                    .is_some_and(is_cjk_char);
                let curr_cjk = g.unicode.chars().next().is_some_and(is_cjk_char);
                if gap > prev_fs * 0.25
                    && !spans.last().is_some_and(|s| s.text.ends_with(' '))
                    && !g.unicode.starts_with(' ')
                    && !last_cjk
                    && !curr_cjk
                {
                    push_piece(&mut spans, " ", &fam, g.font_size_pt, g.color, g.bold, g.italic);
                    char_quads.push((
                        " ".to_string(),
                        to_local(RectPt::new(prev_rect.x1, g_rect.y0, g_rect.x0, g_rect.y1)),
                    ));
                }
            }
            push_piece(&mut spans, &g.unicode, &fam, g.font_size_pt, g.color, g.bold, g.italic);
            char_quads.push((g.unicode.clone(), to_local(g_rect)));
            prev_physical_rect = Some(g_rect);
            prev_fs = g.font_size_pt;
        }

        if line_idx + 1 < lines.len() {
            let next_ln = &lines[line_idx + 1];
            let hard_break = box_w > ln.font_size_pt * 8.0
                && (block_bounds.x1 - ln.bounds.x1) > ln.font_size_pt * 2.5;
            let eol_local = to_local(RectPt::new(
                ln.bounds.x1,
                ln.bounds.y0,
                ln.bounds.x1 + 2.0,
                ln.bounds.y1,
            ));
            if hard_break {
                if let Some(last) = spans.last_mut() {
                    last.text.push('\n');
                    char_quads.push(("\n".to_string(), eol_local));
                }
            } else {
                let prev_cjk = spans
                    .last()
                    .and_then(|s| s.text.chars().last())
                    .is_some_and(is_cjk_char);
                let next_cjk = next_ln
                    .glyphs
                    .first()
                    .and_then(|g| g.unicode.chars().next())
                    .is_some_and(is_cjk_char);
                if !prev_cjk && !next_cjk {
                    if let Some(last) = spans.last_mut() {
                        if !last.text.ends_with(' ') {
                            last.text.push(' ');
                            char_quads.push((" ".to_string(), eol_local));
                        }
                    }
                }
            }
        }
    }

    (spans, char_quads)
}

fn overlaps_raster_image(bounds: &RectPt, images: &[RasterImagePlacement]) -> bool {
    let area = (bounds.width() * bounds.height()).max(1e-4);
    for img in images {
        let ix0 = bounds.x0.max(img.page_bounds.x0);
        let iy0 = bounds.y0.max(img.page_bounds.y0);
        let ix1 = bounds.x1.min(img.page_bounds.x1);
        let iy1 = bounds.y1.min(img.page_bounds.y1);
        if ix1 > ix0 && iy1 > iy0 && ((ix1 - ix0) * (iy1 - iy0)) / area >= 0.60 {
            return true;
        }
    }
    false
}

pub fn reconstruct_paragraphs(
    page: &InterpretedPage,
    granularity: LayoutGranularity,
    starting_block_id: u64,
) -> Vec<EditableBlock> {
    let lines = assemble_lines(&page.glyphs);
    let mut groups: Vec<Vec<AssembledLine>> = Vec::new();
    if granularity == LayoutGranularity::SingleLine {
        groups = lines.into_iter().map(|l| vec![l]).collect();
    } else {
        for ln in lines {
            if let Some(last) = groups.last_mut() {
                if should_merge_lines(last, &ln, &page.barrier_lines) {
                    last.push(ln);
                    continue;
                }
            }
            groups.push(vec![ln]);
        }
    }

    let mut out = Vec::new();
    let mut next_id = starting_block_id.max(1);
    for (idx, grp) in groups.into_iter().enumerate() {
        let mut bounds = grp[0].bounds;
        for l in &grp[1..] {
            bounds = bounds.union(&l.bounds);
        }
        let (spans, original_char_quads) = build_rich_spans_and_quads(&grp, bounds);
        if spans.is_empty() {
            continue;
        }

        let lh = if grp.len() >= 2 {
            let mut dys: Vec<f64> = grp
                .windows(2)
                .map(|w| (w[1].baseline_y - w[0].baseline_y).abs())
                .collect();
            dys.sort_by(f64::total_cmp);
            let med = dys[dys.len() / 2];
            (med / grp[0].font_size_pt.max(1.0)).clamp(1.10, 2.20)
        } else {
            1.32
        };

        let all_glyph_ids: Vec<u64> = grp
            .iter()
            .flat_map(|l| l.glyphs.iter().map(|g| g.glyph_uid))
            .collect();

        let is_clip = grp.iter().any(|l| l.is_clipping);
        let is_skew = grp.iter().any(|l| l.is_skewed);
        let is_hidden_ocr = grp.iter().all(|l| l.is_invisible_ocr);
        let all_verified_unicode = grp
            .iter()
            .all(|l| l.glyphs.iter().all(|g| g.has_verified_unicode));
        let over_img = overlaps_raster_image(&bounds, &page.images);

        let (engine, capability, source) = if is_clip {
            (
                BlockEngineKind::NativeVector,
                EditCapability::ViewOnly,
                SourceAnchor::NativeGlyphs {
                    page_index: page.page_index,
                    glyph_ids: all_glyph_ids,
                    original_bounds: bounds,
                    source_font_postscript: grp[0].font_postscript.clone(),
                    original_char_quads,
                },
            )
        } else if is_hidden_ocr && over_img && all_verified_unicode {
            (
                BlockEngineKind::ScannedImage,
                EditCapability::ScanEditable,
                SourceAnchor::ScanRegion {
                    page_index: page.page_index,
                    original_bounds: bounds,
                    hidden_ocr_glyph_ids: all_glyph_ids,
                    ocr_confidence: 0.95,
                },
            )
        } else if is_skew {
            (
                BlockEngineKind::ScannedImage,
                EditCapability::ManualRegionOnly,
                SourceAnchor::NativeGlyphs {
                    page_index: page.page_index,
                    glyph_ids: all_glyph_ids,
                    original_bounds: bounds,
                    source_font_postscript: grp[0].font_postscript.clone(),
                    original_char_quads,
                },
            )
        } else {
            (
                BlockEngineKind::NativeVector,
                EditCapability::NativeEditable,
                SourceAnchor::NativeGlyphs {
                    page_index: page.page_index,
                    glyph_ids: all_glyph_ids,
                    original_bounds: bounds,
                    source_font_postscript: grp[0].font_postscript.clone(),
                    original_char_quads,
                },
            )
        };

        let content = BlockContent::Text {
            spans,
            line_height_factor: (lh * 100.0).round() / 100.0,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let geom = ParagraphGeometry::from_page_rect(bounds);

        out.push(EditableBlock {
            id: BlockId(next_id),
            engine,
            capability,
            source,
            original_content: content.clone(),
            original_geometry: geom,
            current: content,
            geometry: geom,
            scan_params: ScanRepairParams::default(),
            synthesized_patch: None,
            z_order: (idx as u64) + 1,
            dirty: false,
            version: 0,
        });
        next_id += 1;
    }

    out
}
