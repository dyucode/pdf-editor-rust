use cosmic_text::{Align, Attrs, Buffer, Family, Metrics, Shaping, Style, Weight, Wrap};
use unicode_segmentation::UnicodeSegmentation;

use crate::document::{ColorRgba, RichSpan, TextAlignment};
use crate::geometry::RectPt;

use super::caret::CaretStop;
use super::font_match::FontCatalog;
use super::paragraph::{
    LineLayout, OverflowInfo, ParagraphLayout, ParagraphLayoutMode, PositionedGlyph, TextCluster,
};

fn is_closing_kinsoku(ch: char) -> bool {
    "，。！？；：、）》】”’,.!?;:)]}%>".contains(ch)
}

fn is_opening_kinsoku(ch: char) -> bool {
    "（《【“‘([{".contains(ch)
}

pub fn shape_paragraph(
    catalog: &mut FontCatalog,
    spans: &[RichSpan],
    local_bounds: RectPt,
    line_height_factor: f64,
    alignment: TextAlignment,
) -> ParagraphLayout {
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
        };
    }

    let dominant_size = spans
        .iter()
        .map(|s| s.font_size_pt)
        .fold(11.5f64, f64::max)
        .max(4.0);
    let lh_factor = line_height_factor.clamp(1.0, 3.0);
    let base_line_h = (dominant_size * lh_factor).max(dominant_size * 1.05);

    // Pre-match font families BEFORE borrowing `catalog.font_system` mutably for Buffer
    let mut matched_families: Vec<String> = Vec::with_capacity(spans.len());
    for sp in spans {
        let m = catalog.match_pdf_font(&sp.font_family, sp.bold, sp.italic, &sp.text);
        matched_families.push(m.family_name);
    }

    let mut plain_text = String::new();
    let mut span_byte_ranges = Vec::with_capacity(spans.len());
    for sp in spans {
        let start = plain_text.len();
        plain_text.push_str(&sp.text);
        span_byte_ranges.push(start..plain_text.len());
    }

    // Shape raw glyphs via cosmic-text with infinite width per hard-newline paragraph first so we
    // control exact Kinsoku CJK + Latin wrapping, alignment, and per-span metrics deterministically!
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

    // Extract shaped glyph atoms per hard-newline paragraph (`buffer.lines`)
    #[derive(Clone)]
    struct ShapedAtom {
        face_key: super::font_match::FontFaceKey,
        orig_gid: u16,
        global_range: std::ops::Range<usize>,
        text: String,
        x_offset_pt: f64,
        y_offset_pt: f64,
        advance_pt: f64,
        font_size_pt: f64,
        color: ColorRgba,
        syn_bold: bool,
        syn_italic: bool,
    }

    let fallback_key = catalog.ordered_keys[0];
    let mut hard_paragraphs: Vec<(std::ops::Range<usize>, bool, Vec<ShapedAtom>)> = Vec::new();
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

    let mut raw_runs_by_line: Vec<Vec<ShapedAtom>> = vec![Vec::new(); line_byte_starts.len()];
    for run in buffer.layout_runs() {
        let li = run.line_i;
        if li >= line_byte_starts.len() {
            continue;
        }
        let (line_global_start, line_global_end, _) = line_byte_starts[li];
        let mut last_emitted_cluster: Option<std::ops::Range<usize>> = None;

        for g in run.glyphs.iter() {
            let g_start = (line_global_start + g.start).min(line_global_end);
            let g_end = (line_global_start + g.end).min(line_global_end).max(g_start);
            let raw_cluster_str = &plain_text[g_start..g_end];
            // M5: Emit logical Unicode string only on the first glyph of a multi-glyph cluster!
            let cluster_str = if last_emitted_cluster.as_ref() == Some(&(g_start..g_end)) {
                String::new()
            } else {
                last_emitted_cluster = Some(g_start..g_end);
                raw_cluster_str.to_string()
            };
            let span_idx = g.metadata.min(spans.len() - 1);
            let sp = &spans[span_idx];

            // M4: Ensure every shaped glyph maps to a verified registered face & non-zero glyph ID!
            let (face_key, verified_gid, face_has_bold, face_has_italic) = match catalog
                .face_by_fontdb(g.font_id)
                .filter(|_| g.glyph_id != 0)
            {
                Some(fe) => (fe.key, g.glyph_id, fe.bold, fe.italic),
                None => {
                    let probe_ch = raw_cluster_str.chars().next().unwrap_or(' ');
                    catalog
                        .resolve_verified_glyph(&sp.font_family, probe_ch)
                        .or_else(|| catalog.resolve_verified_glyph("", ' '))
                        .unwrap_or((fallback_key, 1, false, false))
                }
            };

            raw_runs_by_line[li].push(ShapedAtom {
                face_key,
                orig_gid: verified_gid,
                global_range: g_start..g_end,
                text: cluster_str,
                x_offset_pt: (g.x_offset * g.font_size) as f64,
                y_offset_pt: (g.y_offset * g.font_size) as f64,
                advance_pt: g.w as f64,
                font_size_pt: sp.font_size_pt,
                color: sp.color,
                syn_bold: sp.bold && !face_has_bold,
                syn_italic: sp.italic && !face_has_italic,
            });
        }
    }

    for (li, (start, end, has_nl)) in line_byte_starts.into_iter().enumerate() {
        hard_paragraphs.push((start..end, has_nl, std::mem::take(&mut raw_runs_by_line[li])));
    }

    // Wrap each hard paragraph into visual lines within `box_w`, enforcing word breaks & Kinsoku CJK rules
    let mut wrapped_lines_atoms: Vec<(std::ops::Range<usize>, bool, Vec<ShapedAtom>)> = Vec::new();

    for (para_range, ended_hard, atoms) in hard_paragraphs {
        if atoms.is_empty() {
            wrapped_lines_atoms.push((para_range, ended_hard, Vec::new()));
            continue;
        }

        // Group atoms into breakable units:
        // - contiguous ASCII alphanumeric/symbol word stays together as one unit
        // - CJK / space is individual unit
        // - attach closing Kinsoku punctuation to preceding unit and opening Kinsoku to following unit!
        let mut units: Vec<Vec<ShapedAtom>> = Vec::new();
        let mut i = 0;
        while i < atoms.len() {
            let first_ch = atoms[i].text.chars().next().unwrap_or(' ');
            if first_ch.is_ascii_alphanumeric() || "_./:@#+-".contains(first_ch) {
                let mut word = vec![atoms[i].clone()];
                i += 1;
                while i < atoms.len() {
                    let ch = atoms[i].text.chars().next().unwrap_or(' ');
                    if ch.is_ascii_alphanumeric() || "_./:@#+-".contains(ch) {
                        word.push(atoms[i].clone());
                        i += 1;
                    } else {
                        break;
                    }
                }
                units.push(word);
            } else {
                units.push(vec![atoms[i].clone()]);
                i += 1;
            }
        }

        // Merge opening Kinsoku forward into next unit
        let mut k = 0;
        while k + 1 < units.len() {
            let last_ch = units[k]
                .last()
                .and_then(|a| a.text.chars().last())
                .unwrap_or(' ');
            if is_opening_kinsoku(last_ch) {
                let next_u = units.remove(k + 1);
                units[k].extend(next_u);
            } else {
                k += 1;
            }
        }
        // Merge closing Kinsoku backward into preceding non-whitespace unit
        let mut m = 1;
        while m < units.len() {
            let first_ch = units[m]
                .first()
                .and_then(|a| a.text.chars().next())
                .unwrap_or(' ');
            let prev_is_space = units[m - 1]
                .last()
                .is_some_and(|a| a.text.trim().is_empty());
            if is_closing_kinsoku(first_ch) && !prev_is_space {
                let cur_u = units.remove(m);
                units[m - 1].extend(cur_u);
            } else {
                m += 1;
            }
        }

        let mut cur_atoms: Vec<ShapedAtom> = Vec::new();
        let mut cur_w = 0.0f64;

        for unit in units {
            // Skip leading ASCII space at start of a soft-wrapped line
            if cur_atoms.is_empty() && unit.len() == 1 && unit[0].text == " " {
                continue;
            }
            let unit_w: f64 = unit.iter().map(|a| a.advance_pt).sum();
            if !cur_atoms.is_empty() && cur_w + unit_w > box_w {
                let l_start = cur_atoms.first().unwrap().global_range.start;
                let l_end = cur_atoms.last().unwrap().global_range.end;
                wrapped_lines_atoms.push((l_start..l_end, false, std::mem::take(&mut cur_atoms)));
                cur_w = 0.0;

                if unit.len() == 1 && unit[0].text == " " {
                    continue;
                }
            }

            // If single oversized unit exceeds empty line box_w, split atom-by-atom
            if cur_atoms.is_empty() && unit_w > box_w && unit.len() > 1 {
                for atom in unit {
                    if !cur_atoms.is_empty() && cur_w + atom.advance_pt > box_w {
                        let ls = cur_atoms.first().unwrap().global_range.start;
                        let le = cur_atoms.last().unwrap().global_range.end;
                        wrapped_lines_atoms.push((ls..le, false, std::mem::take(&mut cur_atoms)));
                        cur_w = 0.0;
                    }
                    cur_w += atom.advance_pt;
                    cur_atoms.push(atom);
                }
            } else {
                cur_w += unit_w;
                cur_atoms.extend(unit);
            }
        }

        if !cur_atoms.is_empty() {
            let ls = cur_atoms.first().unwrap().global_range.start;
            let le = cur_atoms.last().unwrap().global_range.end;
            wrapped_lines_atoms.push((ls..le, ended_hard, cur_atoms));
        } else {
            wrapped_lines_atoms.push((para_range.end..para_range.end, ended_hard, Vec::new()));
        }
    }

    // Position lines, glyphs, clusters, carets, and compute overflow
    let mut lines = Vec::with_capacity(wrapped_lines_atoms.len());
    let mut glyphs = Vec::new();
    let mut clusters = Vec::new();
    let mut carets = Vec::new();

    let mut cur_top_y = 0.0f64;
    let mut hidden_line_count = 0usize;

    for (line_idx, (l_range, ended_hard, line_atoms)) in wrapped_lines_atoms.into_iter().enumerate()
    {
        let line_max_fs = line_atoms
            .iter()
            .map(|a| a.font_size_pt)
            .fold(dominant_size, f64::max);
        let line_h = (line_max_fs * lh_factor).max(line_max_fs * 1.05);
        let baseline_y = cur_top_y + line_max_fs * 0.84;
        let bottom_y = cur_top_y + line_h;

        if bottom_y > box_h + 0.75 {
            hidden_line_count += 1;
        }

        // Trim trailing space width for alignment calculations
        let natural_w: f64 = line_atoms.iter().map(|a| a.advance_pt).sum();
        let trimmed_w: f64 = if line_atoms.last().is_some_and(|a| a.text == " ") {
            (natural_w - line_atoms.last().unwrap().advance_pt).max(0.0)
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
            && line_atoms.len() > 2
            && trimmed_w > box_w * 0.65
            && trimmed_w < box_w
        {
            (box_w - trimmed_w) / ((line_atoms.len() - 1) as f64)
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

        for (ai, atom) in line_atoms.iter().enumerate() {
            let adv = atom.advance_pt + if ai + 1 < line_atoms.len() { extra_per_gap } else { 0.0 };
            glyphs.push(PositionedGlyph {
                face_key: atom.face_key,
                original_gid: atom.orig_gid,
                cluster_byte_range: atom.global_range.clone(),
                unicode_cluster: atom.text.clone(),
                x_pt: x,
                baseline_y_pt: baseline_y,
                x_offset_pt: atom.x_offset_pt,
                y_offset_pt: atom.y_offset_pt,
                advance_pt: adv,
                font_size_pt: atom.font_size_pt,
                color: atom.color,
                synthetic_bold: atom.syn_bold,
                synthetic_italic: atom.syn_italic,
                line_index: line_idx,
            });
            clusters.push(TextCluster {
                byte_range: atom.global_range.clone(),
                text: atom.text.clone(),
                line_index: line_idx,
                x0_pt: x,
                x1_pt: x + adv,
                top_y_pt: cur_top_y,
                bottom_y_pt: bottom_y,
                is_hard_newline: false,
            });

            // Add grapheme-accurate caret stops inside multi-grapheme clusters if any
            let slice = &plain_text[atom.global_range.clone()];
            let g_count = slice.graphemes(true).count().max(1);
            for (gi, (rel_b, g_str)) in slice.grapheme_indices(true).enumerate() {
                let end_byte = atom.global_range.start + rel_b + g_str.len();
                let frac = ((gi + 1) as f64) / (g_count as f64);
                carets.push(CaretStop {
                    byte_index: end_byte,
                    line_index: line_idx,
                    x_pt: x + adv * frac,
                    top_y_pt: cur_top_y,
                    bottom_y_pt: bottom_y,
                });
            }
            x += adv;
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
    let floor = min_scale.clamp(0.40, 1.0);
    let initial = shape_paragraph(catalog, spans, local_bounds, line_height_factor, alignment);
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
    let mut best_layout = shape_paragraph(
        catalog,
        &scale_spans(floor),
        local_bounds,
        line_height_factor,
        alignment,
    );

    for _ in 0..10 {
        let mid = 0.5 * (lo + hi);
        let cand = shape_paragraph(
            catalog,
            &scale_spans(mid),
            local_bounds,
            line_height_factor,
            alignment,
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

/// Single shared layout resolver used identically by interactive `ParagraphEditingSession`,
/// PDF vector writeback, and scanned raster compositing (fixes M10).
pub fn resolve_paragraph_layout(
    catalog: &mut FontCatalog,
    spans: &[RichSpan],
    local_bounds: RectPt,
    line_height_factor: f64,
    alignment: TextAlignment,
    auto_shrink: bool,
) -> ParagraphLayout {
    if auto_shrink {
        fit_paragraph_font_scale(
            catalog,
            spans,
            local_bounds,
            line_height_factor,
            alignment,
            0.65,
        )
        .1
    } else {
        shape_paragraph(catalog, spans, local_bounds, line_height_factor, alignment)
    }
}
