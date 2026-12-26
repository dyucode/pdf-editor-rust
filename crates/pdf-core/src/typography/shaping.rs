use cosmic_text::{Align, Attrs, Buffer, Family, Metrics, Shaping, Style, Weight, Wrap};
use unicode_segmentation::UnicodeSegmentation;

use crate::document::{ColorRgba, RichSpan, TextAlignment};
use crate::geometry::RectPt;

use super::caret::CaretStop;
use super::font_match::{FontCatalog, FontFaceKey};
use super::paragraph::{
    LineLayout, OverflowInfo, ParagraphLayout, ParagraphLayoutMode, PositionedGlyph, TextCluster,
};

fn is_closing_kinsoku(ch: char) -> bool {
    "，。！？；：、）》】”’,.!?;:)]}%>".contains(ch)
}

fn is_opening_kinsoku(ch: char) -> bool {
    "（《【“‘([{".contains(ch)
}

#[derive(Clone)]
struct ClusterGlyphPiece {
    face_key: FontFaceKey,
    orig_gid: u16,
    x_offset_pt: f64,
    y_offset_pt: f64,
    advance_pt: f64,
    font_size_pt: f64,
    color: ColorRgba,
    syn_bold: bool,
    syn_italic: bool,
}

#[derive(Clone)]
struct ShapedCluster {
    global_range: std::ops::Range<usize>,
    text: String,
    pieces: Vec<ClusterGlyphPiece>,
}

impl ShapedCluster {
    fn advance_pt(&self) -> f64 {
        self.pieces.iter().map(|p| p.advance_pt).sum()
    }

    fn max_font_size(&self, fallback: f64) -> f64 {
        self.pieces
            .iter()
            .map(|p| p.font_size_pt)
            .fold(fallback, f64::max)
    }
}

pub fn shape_paragraph(
    catalog: &mut FontCatalog,
    spans: &[RichSpan],
    local_bounds: RectPt,
    line_height_factor: f64,
    alignment: TextAlignment,
) -> ParagraphLayout {
    shape_paragraph_with_horiz_scale(
        catalog,
        spans,
        local_bounds,
        line_height_factor,
        alignment,
        100.0,
    )
}

pub fn shape_paragraph_with_horiz_scale(
    catalog: &mut FontCatalog,
    spans: &[RichSpan],
    local_bounds: RectPt,
    line_height_factor: f64,
    alignment: TextAlignment,
    horiz_scale_pct: f32,
) -> ParagraphLayout {
    let h_factor = (horiz_scale_pct as f64 / 100.0).clamp(0.75, 1.30);
    let box_w = local_bounds.width().max(12.0);
    let box_h = local_bounds.height().max(8.0);

    if spans.is_empty() || spans.iter().all(|s| s.text.is_empty()) {
        return ParagraphLayout {
            mode: ParagraphLayoutMode::EditedReflow,
            plain_text: String::new(),
            bounds_local: local_bounds,
            lines: vec![LineLayout {
                line_index: 0,
                byte_range: 0..0,
                baseline_y_pt: 11.0,
                top_y_pt: 0.0,
                bottom_y_pt: 14.0,
                width_pt: 0.0,
                ended_with_hard_break: false,
            }],
            glyphs: Vec::new(),
            clusters: Vec::new(),
            carets: vec![CaretStop {
                byte_index: 0,
                line_index: 0,
                x_pt: 0.0,
                top_y_pt: 0.0,
                bottom_y_pt: 14.0,
            }],
            overflow: None,
            missing_characters: Vec::new(),
            horiz_scale_applied: h_factor,
        };
    }

    let dominant_size = spans
        .iter()
        .map(|s| s.font_size_pt)
        .fold(11.5f64, f64::max)
        .max(4.0);
    let lh_factor = line_height_factor.clamp(1.0, 3.0);
    let base_line_h = (dominant_size * lh_factor).max(dominant_size * 1.05);

    let mut matched_families: Vec<String> = Vec::with_capacity(spans.len());
    for sp in spans {
        let m = catalog.match_pdf_font(&sp.font_family, sp.bold, sp.italic, &sp.text);
        matched_families.push(m.family_name);
    }

    let mut plain_text = String::new();
    for sp in spans {
        plain_text.push_str(&sp.text);
    }

    if catalog.ordered_keys.is_empty() {
        let mut missing_characters = Vec::new();
        for ch in plain_text.chars() {
            if !ch.is_control() && !ch.is_whitespace() && !missing_characters.contains(&ch) {
                missing_characters.push(ch);
            }
        }
        return ParagraphLayout {
            mode: ParagraphLayoutMode::EditedReflow,
            plain_text,
            bounds_local: local_bounds,
            lines: vec![LineLayout {
                line_index: 0,
                byte_range: 0..0,
                baseline_y_pt: dominant_size,
                top_y_pt: 0.0,
                bottom_y_pt: base_line_h,
                width_pt: 0.0,
                ended_with_hard_break: false,
            }],
            glyphs: Vec::new(),
            clusters: Vec::new(),
            carets: vec![CaretStop {
                byte_index: 0,
                line_index: 0,
                x_pt: 0.0,
                top_y_pt: 0.0,
                bottom_y_pt: base_line_h,
            }],
            overflow: None,
            missing_characters,
            horiz_scale_applied: h_factor,
        };
    }

    let mut buffer = Buffer::new(
        &mut catalog.font_system,
        Metrics::new(dominant_size as f32, base_line_h as f32),
    );
    buffer.set_wrap(Wrap::None);
    buffer.set_size(None, None);

    let cosmic_align = match alignment {
        TextAlignment::Left => Some(Align::Left),
        TextAlignment::Center => Some(Align::Center),
        TextAlignment::Right => Some(Align::Right),
        TextAlignment::Justify => Some(Align::Justified),
    };

    let mut rich_pieces: Vec<(&str, Attrs)> = Vec::with_capacity(spans.len());
    for (idx, sp) in spans.iter().enumerate() {
        let mut attrs = Attrs::new()
            .family(Family::Name(matched_families[idx].as_str()))
            .metadata(idx)
            .metrics(Metrics::new(
                sp.font_size_pt as f32,
                (sp.font_size_pt * lh_factor) as f32,
            ));
        if sp.bold {
            attrs = attrs.weight(Weight::BOLD);
        }
        if sp.italic {
            attrs = attrs.style(Style::Italic);
        }
        rich_pieces.push((sp.text.as_str(), attrs));
    }

    buffer.set_rich_text(
        rich_pieces,
        &Attrs::new(),
        Shaping::Advanced,
        cosmic_align,
    );
    buffer.shape_until_scroll(&mut catalog.font_system, false);

    let mut line_byte_starts: Vec<(usize, usize, bool)> = Vec::new();
    {
        let mut cursor = 0usize;
        for part in plain_text.split('\n') {
            let start = cursor;
            let end = start + part.len();
            let has_nl = end < plain_text.len();
            line_byte_starts.push((start, end, has_nl));
            cursor = end + usize::from(has_nl);
        }
    }

    let mut missing_characters: Vec<char> = Vec::new();
    let mut clusters_by_line: Vec<Vec<ShapedCluster>> = vec![Vec::new(); line_byte_starts.len()];
    let mut saw_any_shaped_glyph = false;

    for run in buffer.layout_runs() {
        let li = run.line_i;
        if li >= line_byte_starts.len() {
            continue;
        }
        let (line_global_start, line_global_end, _) = line_byte_starts[li];
        let line_clusters = &mut clusters_by_line[li];

        for g in run.glyphs.iter() {
            saw_any_shaped_glyph = true;
            let g_start = (line_global_start + g.start).min(line_global_end);
            let g_end = (line_global_start + g.end).min(line_global_end).max(g_start);
            let raw_cluster_str = &plain_text[g_start..g_end];
            let span_idx = g.metadata.min(spans.len() - 1);
            let sp = &spans[span_idx];

            let mut resolved_pieces: Vec<ClusterGlyphPiece> = Vec::new();

            if let Some(fe) = catalog
                .face_by_fontdb(g.font_id)
                .filter(|_| g.glyph_id != 0)
            {
                resolved_pieces.push(ClusterGlyphPiece {
                    face_key: fe.key,
                    orig_gid: g.glyph_id,
                    x_offset_pt: (g.x_offset * g.font_size) as f64 * h_factor,
                    y_offset_pt: (g.y_offset * g.font_size) as f64,
                    advance_pt: (g.w as f64) * h_factor,
                    font_size_pt: sp.font_size_pt,
                    color: sp.color,
                    syn_bold: sp.bold && !fe.bold,
                    syn_italic: sp.italic && !fe.italic,
                });
            } else {
                // R2-M1: Reshape affected cluster character-by-character against verified embeddable faces!
                // Never silently substitute space ' ' or arbitrary GID 1 when coverage is missing!
                for ch in raw_cluster_str.chars() {
                    if let Some((fkey, vgid, adv_em, fbold, fitalic)) =
                        catalog.resolve_verified_glyph_with_advance(&sp.font_family, ch)
                    {
                        resolved_pieces.push(ClusterGlyphPiece {
                            face_key: fkey,
                            orig_gid: vgid,
                            x_offset_pt: 0.0,
                            y_offset_pt: 0.0,
                            advance_pt: adv_em * sp.font_size_pt * h_factor,
                            font_size_pt: sp.font_size_pt,
                            color: sp.color,
                            syn_bold: sp.bold && !fbold,
                            syn_italic: sp.italic && !fitalic,
                        });
                    } else if !ch.is_control() && !missing_characters.contains(&ch) {
                        missing_characters.push(ch);
                    }
                }
            }

            if resolved_pieces.is_empty() {
                continue;
            }

            // R2-M2: Group continuation glyphs sharing the exact same source byte range into ONE logical ShapedCluster!
            if let Some(last_cl) = line_clusters.last_mut() {
                if last_cl.global_range == (g_start..g_end) {
                    last_cl.pieces.extend(resolved_pieces);
                    continue;
                }
            }

            line_clusters.push(ShapedCluster {
                global_range: g_start..g_end,
                text: raw_cluster_str.to_string(),
                pieces: resolved_pieces,
            });
        }
    }

    if !saw_any_shaped_glyph {
        for ch in plain_text.chars() {
            if !ch.is_control() && !ch.is_whitespace() && !missing_characters.contains(&ch) {
                missing_characters.push(ch);
            }
        }
    }

    let mut hard_paragraphs: Vec<(std::ops::Range<usize>, bool, Vec<ShapedCluster>)> = Vec::new();
    for (li, (start, end, has_nl)) in line_byte_starts.into_iter().enumerate() {
        hard_paragraphs.push((
            start..end,
            has_nl,
            std::mem::take(&mut clusters_by_line[li]),
        ));
    }

    // Wrap each hard paragraph into visual lines within `box_w` at logical cluster boundaries
    let mut wrapped_lines: Vec<(std::ops::Range<usize>, bool, Vec<ShapedCluster>)> = Vec::new();

    for (para_range, ended_hard, clusters_in_para) in hard_paragraphs {
        if clusters_in_para.is_empty() {
            wrapped_lines.push((para_range, ended_hard, Vec::new()));
            continue;
        }

        let mut units: Vec<Vec<ShapedCluster>> = Vec::new();
        let mut i = 0;
        while i < clusters_in_para.len() {
            let first_ch = clusters_in_para[i].text.chars().next().unwrap_or(' ');
            if first_ch.is_ascii_alphanumeric() || "_./:@#+-".contains(first_ch) {
                let mut word = vec![clusters_in_para[i].clone()];
                i += 1;
                while i < clusters_in_para.len() {
                    let ch = clusters_in_para[i].text.chars().next().unwrap_or(' ');
                    if ch.is_ascii_alphanumeric() || "_./:@#+-".contains(ch) {
                        word.push(clusters_in_para[i].clone());
                        i += 1;
                    } else {
                        break;
                    }
                }
                units.push(word);
            } else {
                units.push(vec![clusters_in_para[i].clone()]);
                i += 1;
            }
        }

        // Merge opening Kinsoku forward
        let mut k = 0;
        while k + 1 < units.len() {
            let last_ch = units[k]
                .last()
                .and_then(|c| c.text.chars().last())
                .unwrap_or(' ');
            if is_opening_kinsoku(last_ch) {
                let next_u = units.remove(k + 1);
                units[k].extend(next_u);
            } else {
                k += 1;
            }
        }
        // Merge closing Kinsoku backward
        let mut m = 1;
        while m < units.len() {
            let first_ch = units[m]
                .first()
                .and_then(|c| c.text.chars().next())
                .unwrap_or(' ');
            let prev_is_space = units[m - 1]
                .last()
                .is_some_and(|c| c.text.trim().is_empty());
            if is_closing_kinsoku(first_ch) && !prev_is_space {
                let cur_u = units.remove(m);
                units[m - 1].extend(cur_u);
            } else {
                m += 1;
            }
        }

        let mut cur_line: Vec<ShapedCluster> = Vec::new();
        let mut cur_w = 0.0f64;

        for unit in units {
            if cur_line.is_empty() && unit.len() == 1 && unit[0].text == " " {
                continue;
            }
            let unit_w: f64 = unit.iter().map(ShapedCluster::advance_pt).sum();
            if !cur_line.is_empty() && cur_w + unit_w > box_w {
                let l_start = cur_line.first().unwrap().global_range.start;
                let l_end = cur_line.last().unwrap().global_range.end;
                wrapped_lines.push((l_start..l_end, false, std::mem::take(&mut cur_line)));
                cur_w = 0.0;

                if unit.len() == 1 && unit[0].text == " " {
                    continue;
                }
            }

            if cur_line.is_empty() && unit_w > box_w && unit.len() > 1 {
                for cl in unit {
                    let cw = cl.advance_pt();
                    if !cur_line.is_empty() && cur_w + cw > box_w {
                        let ls = cur_line.first().unwrap().global_range.start;
                        let le = cur_line.last().unwrap().global_range.end;
                        wrapped_lines.push((ls..le, false, std::mem::take(&mut cur_line)));
                        cur_w = 0.0;
                    }
                    cur_w += cw;
                    cur_line.push(cl);
                }
            } else {
                cur_w += unit_w;
                cur_line.extend(unit);
            }
        }

        if !cur_line.is_empty() {
            let ls = cur_line.first().unwrap().global_range.start;
            let le = cur_line.last().unwrap().global_range.end;
            wrapped_lines.push((ls..le, ended_hard, cur_line));
        } else {
            wrapped_lines.push((para_range.end..para_range.end, ended_hard, Vec::new()));
        }
    }

    let mut lines = Vec::with_capacity(wrapped_lines.len());
    let mut glyphs = Vec::new();
    let mut clusters = Vec::new();
    let mut carets = Vec::new();

    let mut cur_top_y = 0.0f64;
    let mut hidden_line_count = 0usize;

    for (line_idx, (l_range, ended_hard, line_cls)) in wrapped_lines.into_iter().enumerate() {
        let line_max_fs = line_cls
            .iter()
            .map(|c| c.max_font_size(dominant_size))
            .fold(dominant_size, f64::max);
        let line_h = (line_max_fs * lh_factor).max(line_max_fs * 1.05);
        let baseline_y = cur_top_y + line_max_fs * 0.84;
        let bottom_y = cur_top_y + line_h;

        if bottom_y > box_h + 0.75 {
            hidden_line_count += 1;
        }

        let natural_w: f64 = line_cls.iter().map(ShapedCluster::advance_pt).sum();
        let trimmed_w: f64 = if line_cls.last().is_some_and(|c| c.text == " ") {
            (natural_w - line_cls.last().unwrap().advance_pt()).max(0.0)
        } else {
            natural_w
        };

        let start_x = match alignment {
            TextAlignment::Center => ((box_w - trimmed_w) * 0.5).max(0.0),
            TextAlignment::Right => (box_w - trimmed_w).max(0.0),
            TextAlignment::Left | TextAlignment::Justify => 0.0,
        };

        let extra_per_gap = if alignment == TextAlignment::Justify
            && !ended_hard
            && line_cls.len() > 2
            && trimmed_w > box_w * 0.65
            && trimmed_w < box_w
        {
            (box_w - trimmed_w) / ((line_cls.len() - 1) as f64)
        } else {
            0.0
        };

        let mut x = start_x;
        carets.push(CaretStop {
            byte_index: l_range.start,
            line_index: line_idx,
            x_pt: x,
            top_y_pt: cur_top_y,
            bottom_y_pt: bottom_y,
        });

        for (ci, cl) in line_cls.iter().enumerate() {
            let cl_extra = if ci + 1 < line_cls.len() {
                extra_per_gap
            } else {
                0.0
            };
            let cl_adv = cl.advance_pt() + cl_extra;
            let piece_count = cl.pieces.len();
            let mut piece_x = x;

            for (pi, piece) in cl.pieces.iter().enumerate() {
                let p_adv = piece.advance_pt + if pi + 1 == piece_count { cl_extra } else { 0.0 };
                glyphs.push(PositionedGlyph {
                    face_key: piece.face_key,
                    original_gid: piece.orig_gid,
                    cluster_byte_range: cl.global_range.clone(),
                    unicode_cluster: cl.text.clone(),
                    is_cluster_start: pi == 0,
                    is_cluster_end: pi + 1 == piece_count,
                    cluster_glyph_count: piece_count,
                    x_pt: piece_x,
                    baseline_y_pt: baseline_y,
                    x_offset_pt: piece.x_offset_pt,
                    y_offset_pt: piece.y_offset_pt,
                    advance_pt: p_adv,
                    font_size_pt: piece.font_size_pt,
                    color: piece.color,
                    synthetic_bold: piece.syn_bold,
                    synthetic_italic: piece.syn_italic,
                    line_index: line_idx,
                });
                piece_x += p_adv;
            }

            // R2-M2: Emit TextCluster and grapheme CaretStops ONCE per logical cluster!
            clusters.push(TextCluster {
                byte_range: cl.global_range.clone(),
                text: cl.text.clone(),
                line_index: line_idx,
                x0_pt: x,
                x1_pt: x + cl_adv,
                top_y_pt: cur_top_y,
                bottom_y_pt: bottom_y,
                is_hard_newline: false,
            });

            let slice = &plain_text[cl.global_range.clone()];
            let g_count = slice.graphemes(true).count().max(1);
            for (gi, (rel_b, g_str)) in slice.grapheme_indices(true).enumerate() {
                let end_byte = cl.global_range.start + rel_b + g_str.len();
                let frac = ((gi + 1) as f64) / (g_count as f64);
                carets.push(CaretStop {
                    byte_index: end_byte,
                    line_index: line_idx,
                    x_pt: x + cl_adv * frac,
                    top_y_pt: cur_top_y,
                    bottom_y_pt: bottom_y,
                });
            }
            x += cl_adv;
        }

        lines.push(LineLayout {
            line_index: line_idx,
            byte_range: l_range,
            baseline_y_pt: baseline_y,
            top_y_pt: cur_top_y,
            bottom_y_pt: bottom_y,
            width_pt: trimmed_w,
            ended_with_hard_break: ended_hard,
        });

        cur_top_y = bottom_y;
    }

    let overflow = if hidden_line_count > 0 {
        Some(OverflowInfo {
            hidden_line_count,
            required_height_pt: cur_top_y,
        })
    } else {
        None
    };

    ParagraphLayout {
        mode: ParagraphLayoutMode::EditedReflow,
        plain_text,
        bounds_local: local_bounds,
        lines,
        glyphs,
        clusters,
        carets,
        overflow,
        missing_characters,
        horiz_scale_applied: h_factor,
    }
}

pub fn fit_paragraph_font_scale(
    catalog: &mut FontCatalog,
    spans: &[RichSpan],
    local_bounds: RectPt,
    line_height_factor: f64,
    alignment: TextAlignment,
    min_scale: f64,
) -> (f64, ParagraphLayout) {
    fit_paragraph_font_scale_with_horiz_scale(
        catalog,
        spans,
        local_bounds,
        line_height_factor,
        alignment,
        min_scale,
        100.0,
    )
}

pub fn fit_paragraph_font_scale_with_horiz_scale(
    catalog: &mut FontCatalog,
    spans: &[RichSpan],
    local_bounds: RectPt,
    line_height_factor: f64,
    alignment: TextAlignment,
    min_scale: f64,
    horiz_scale_pct: f32,
) -> (f64, ParagraphLayout) {
    let floor = min_scale.clamp(0.40, 1.0);
    let initial = shape_paragraph_with_horiz_scale(
        catalog,
        spans,
        local_bounds,
        line_height_factor,
        alignment,
        horiz_scale_pct,
    );
    if initial.overflow.is_none() {
        return (1.0, initial);
    }

    let scale_spans = |factor: f64| -> Vec<RichSpan> {
        spans
            .iter()
            .map(|s| {
                let mut c = s.clone();
                c.font_size_pt = (c.font_size_pt * factor).max(4.5);
                c
            })
            .collect()
    };

    let mut lo = floor;
    let mut hi = 1.0;
    let mut best_scale = floor;
    let mut best_layout = shape_paragraph_with_horiz_scale(
        catalog,
        &scale_spans(floor),
        local_bounds,
        line_height_factor,
        alignment,
        horiz_scale_pct,
    );

    for _ in 0..10 {
        let mid = 0.5 * (lo + hi);
        let cand = shape_paragraph_with_horiz_scale(
            catalog,
            &scale_spans(mid),
            local_bounds,
            line_height_factor,
            alignment,
            horiz_scale_pct,
        );
        if cand.overflow.is_none() {
            best_scale = mid;
            best_layout = cand;
            lo = mid;
        } else {
            hi = mid;
        }
    }

    ((best_scale * 1000.0).round() / 1000.0, best_layout)
}

pub fn resolve_paragraph_layout(
    catalog: &mut FontCatalog,
    spans: &[RichSpan],
    local_bounds: RectPt,
    line_height_factor: f64,
    alignment: TextAlignment,
    auto_shrink: bool,
) -> ParagraphLayout {
    resolve_paragraph_layout_with_horiz_scale(
        catalog,
        spans,
        local_bounds,
        line_height_factor,
        alignment,
        auto_shrink,
        100.0,
    )
}

pub fn resolve_paragraph_layout_with_horiz_scale(
    catalog: &mut FontCatalog,
    spans: &[RichSpan],
    local_bounds: RectPt,
    line_height_factor: f64,
    alignment: TextAlignment,
    auto_shrink: bool,
    horiz_scale_pct: f32,
) -> ParagraphLayout {
    if auto_shrink {
        fit_paragraph_font_scale_with_horiz_scale(
            catalog,
            spans,
            local_bounds,
            line_height_factor,
            alignment,
            0.65,
            horiz_scale_pct,
        )
        .1
    } else {
        shape_paragraph_with_horiz_scale(
            catalog,
            spans,
            local_bounds,
            line_height_factor,
            alignment,
            horiz_scale_pct,
        )
    }
}
