use image::RgbImage;

use crate::document::{ColorRgba, RichSpan, TextAlignment};
use crate::geometry::RectPt;
use crate::typography::{shape_paragraph, FontCatalog};

use super::composite::rasterize_layout_to_rgba;
use super::mask::InkPaperSample;

#[derive(Debug, Clone)]
pub struct ScannedFontFit {
    pub font_family: String,
    pub display_label: String,
    pub bold: bool,
    pub italic: bool,
    pub horiz_scale_pct: f32,
    pub stroke_weight_delta: f32,
    pub scan_realism: f32,
    pub confidence: f32,
}

impl Default for ScannedFontFit {
    fn default() -> Self {
        Self {
            font_family: "SimSun".to_string(),
            display_label: "宋体".to_string(),
            bold: false,
            italic: false,
            horiz_scale_pct: 100.0,
            stroke_weight_delta: 0.0,
            scan_realism: 0.55,
            confidence: 0.35,
        }
    }
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{2E80}'..='\u{9FFF}').contains(&c)
            || ('\u{F900}'..='\u{FAFF}').contains(&c)
            || ('\u{FF00}'..='\u{FFEF}').contains(&c)
    })
}

fn fallback_for_text(catalog: &FontCatalog, text: &str, bold: bool) -> ScannedFontFit {
    let needs_cjk = contains_cjk(text);
    let hint = if needs_cjk { "SimSun" } else { "Times New Roman" };
    let matched = catalog.match_pdf_font(hint, bold, false, text);
    ScannedFontFit {
        font_family: matched.family_name,
        display_label: matched.display_label,
        bold,
        ..Default::default()
    }
}

fn resample_subrect_to_grid(
    src: &[f32],
    src_stride: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<f32> {
    let sw = (x1.saturating_sub(x0)).max(1) as f32;
    let sh = (y1.saturating_sub(y0)).max(1) as f32;
    let mut out = vec![0.0f32; dst_w * dst_h];
    for dy in 0..dst_h {
        let sy_f = y0 as f32 + ((dy as f32 + 0.5) / dst_h as f32) * sh - 0.5;
        let iy0 = (sy_f.floor().max(y0 as f32) as usize).min(y1 - 1);
        let iy1 = (iy0 + 1).min(y1 - 1);
        let fy = (sy_f - iy0 as f32).clamp(0.0, 1.0);
        for dx in 0..dst_w {
            let sx_f = x0 as f32 + ((dx as f32 + 0.5) / dst_w as f32) * sw - 0.5;
            let ix0 = (sx_f.floor().max(x0 as f32) as usize).min(x1 - 1);
            let ix1 = (ix0 + 1).min(x1 - 1);
            let fx = (sx_f - ix0 as f32).clamp(0.0, 1.0);

            let v00 = src[iy0 * src_stride + ix0];
            let v10 = src[iy0 * src_stride + ix1];
            let v01 = src[iy1 * src_stride + ix0];
            let v11 = src[iy1 * src_stride + ix1];
            let top = v00 * (1.0 - fx) + v10 * fx;
            let bot = v01 * (1.0 - fx) + v11 * fx;
            out[dy * dst_w + dx] = top * (1.0 - fy) + bot * fy;
        }
    }
    out
}

fn compute_shifted_similarity(a: &[f32], b: &[f32], w: usize, h: usize) -> f32 {
    let mut best = -1.0f32;
    for sdy in -1isize..=1 {
        for sdx in -1isize..=1 {
            let mut sum_a = 0.0f32;
            let mut sum_b = 0.0f32;
            let mut count = 0usize;
            for y in 0..h {
                let by = y as isize + sdy;
                if by < 0 || by >= h as isize {
                    continue;
                }
                for x in 0..w {
                    let bx = x as isize + sdx;
                    if bx < 0 || bx >= w as isize {
                        continue;
                    }
                    sum_a += a[y * w + x];
                    sum_b += b[by as usize * w + bx as usize];
                    count += 1;
                }
            }
            if count < 8 {
                continue;
            }
            let mean_a = sum_a / count as f32;
            let mean_b = sum_b / count as f32;

            let mut num = 0.0f32;
            let mut va = 0.0f32;
            let mut vb = 0.0f32;
            let mut inter = 0.0f32;
            let mut uni = 0.0f32;
            let mut grad_dot = 0.0f32;
            let mut grad_na = 0.0f32;
            let mut grad_nb = 0.0f32;

            for y in 0..h {
                let by = y as isize + sdy;
                if by < 0 || by >= h as isize {
                    continue;
                }
                let byu = by as usize;
                for x in 0..w {
                    let bx = x as isize + sdx;
                    if bx < 0 || bx >= w as isize {
                        continue;
                    }
                    let bxu = bx as usize;
                    let av = a[y * w + x];
                    let bv = b[byu * w + bxu];
                    let da = av - mean_a;
                    let db = bv - mean_b;
                    num += da * db;
                    va += da * da;
                    vb += db * db;
                    inter += av.min(bv);
                    uni += av.max(bv);

                    if y + 1 < h && byu + 1 < h {
                        let gay = (a[(y + 1) * w + x] - av).abs();
                        let gby = (b[(byu + 1) * w + bxu] - bv).abs();
                        grad_dot += gay * gby;
                        grad_na += gay * gay;
                        grad_nb += gby * gby;
                    }
                }
            }

            let zncc = if va > 1e-5 && vb > 1e-5 {
                (num / (va.sqrt() * vb.sqrt())).clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let soft_iou = if uni > 1e-5 { inter / uni } else { 0.0 };
            let horiz_edge_cos = if grad_na > 1e-5 && grad_nb > 1e-5 {
                grad_dot / (grad_na.sqrt() * grad_nb.sqrt())
            } else {
                0.0
            };
            let combined = 0.50 * zncc + 0.30 * soft_iou + 0.20 * horiz_edge_cos;
            if combined > best {
                best = combined;
            }
        }
    }
    best
}

/// Visually reverse-matches `recognized_text` against local system/bundled fonts by rendering
/// candidate strips and correlating normalized ink density, horizontal stroke profiles, and aspect ratio,
/// while simultaneously fitting optical blur (`scan_realism`), horizontal scale, and stroke weight delta.
pub fn fit_scanned_font_and_optics(
    catalog: &mut FontCatalog,
    crop: &RgbImage,
    recognized_text: &str,
    sample: &InkPaperSample,
) -> ScannedFontFit {
    let first_line = recognized_text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let probe_text: String = first_line.chars().take(18).collect();
    if probe_text.is_empty() || catalog.ordered_keys.is_empty() || crop.width() < 6 || crop.height() < 6 {
        return fallback_for_text(catalog, recognized_text, sample.is_bold);
    }

    let (w, h) = (crop.width() as usize, crop.height() as usize);
    let paper_luma = 0.299 * sample.paper_color.r as f32
        + 0.587 * sample.paper_color.g as f32
        + 0.114 * sample.paper_color.b as f32;
    let ink_luma = 0.299 * sample.ink_color.r as f32
        + 0.587 * sample.ink_color.g as f32
        + 0.114 * sample.ink_color.b as f32;
    let span = (paper_luma - ink_luma).abs().max(32.0);

    // Check if neutral text pixels exist so saturated red seals don't pollute shape correlation
    let mut neutral_count = 0usize;
    for p in crop.pixels() {
        let luma = 0.299 * p.0[0] as f32 + 0.587 * p.0[1] as f32 + 0.114 * p.0[2] as f32;
        let cmax = p.0[0].max(p.0[1]).max(p.0[2]);
        let cmin = p.0[0].min(p.0[1]).min(p.0[2]);
        if (luma - paper_luma).abs() > 20.0 && cmax - cmin <= 45 {
            neutral_count += 1;
        }
    }
    let filter_chromatic_stamps = neutral_count >= 12;

    let mut raw_ink = vec![0.0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let p = crop.get_pixel(x as u32, y as u32).0;
            if filter_chromatic_stamps {
                let cmax = p[0].max(p[1]).max(p[2]);
                let cmin = p[0].min(p[1]).min(p[2]);
                if cmax - cmin > 55 {
                    continue;
                }
            }
            let luma = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
            let norm = ((luma - paper_luma).abs() / span).clamp(0.0, 1.0);
            if norm > 0.10 {
                raw_ink[y * w + x] = norm;
            }
        }
    }

    // Suppress full-width thin horizontal border lines so underlines don't skew tight glyph height
    if w >= 20 && h >= 10 {
        for y in 0..h {
            let active = (0..w).filter(|&x| raw_ink[y * w + x] > 0.35).count();
            if active * 100 >= w * 78 {
                let quiet_above = y >= 3
                    && (0..w).filter(|&x| raw_ink[(y - 3) * w + x] > 0.30).count() * 100 < w * 25;
                let quiet_below = y + 3 < h
                    && (0..w).filter(|&x| raw_ink[(y + 3) * w + x] > 0.30).count() * 100 < w * 25;
                if quiet_above || quiet_below {
                    for x in 0..w {
                        raw_ink[y * w + x] = 0.0;
                    }
                }
            }
        }
    }

    let mut tx0 = w;
    let mut ty0 = h;
    let mut tx1 = 0usize;
    let mut ty1 = 0usize;
    let mut mid_edge_px = 0usize;
    let mut core_ink_px = 0usize;

    for y in 0..h {
        for x in 0..w {
            let v = raw_ink[y * w + x];
            if v >= 0.24 {
                tx0 = tx0.min(x);
                ty0 = ty0.min(y);
                tx1 = tx1.max(x + 1);
                ty1 = ty1.max(y + 1);
            }
            if (0.14..=0.68).contains(&v) {
                mid_edge_px += 1;
            } else if v > 0.68 {
                core_ink_px += 1;
            }
        }
    }

    if tx1 <= tx0 + 2 || ty1 <= ty0 + 2 {
        return fallback_for_text(catalog, &probe_text, sample.is_bold);
    }

    let edge_ratio = mid_edge_px as f32 / (core_ink_px.max(1) as f32);
    let est_realism = (0.18 + edge_ratio * 0.48).clamp(0.18, 0.90);

    let tight_w = tx1 - tx0;
    let tight_h = ty1 - ty0;
    let target_aspect = tight_w as f32 / tight_h as f32;
    let norm_h = 28usize;
    let norm_w = ((target_aspect * norm_h as f32).round() as usize).clamp(12, 224);
    let target_grid =
        resample_subrect_to_grid(&raw_ink, w, tx0, ty0, tx1, ty1, norm_w, norm_h);
    let target_footprint = target_grid.iter().filter(|&&v| v >= 0.28).count() as f32
        / (target_grid.len().max(1) as f32);

    let needs_cjk = contains_cjk(&probe_text);

    // Collect deduplicated real faces `(family_name, display_label, bold, italic)` from catalog.
    // Single-weight CJK serifs (SimSun/FangSong/KaiTi) model copier ink spread continuously via
    // `stroke_weight_delta` rather than harsh fake-bolding, while families with real bold faces
    // (YaHei Bold, Times Bold, Arial Bold, Courier Bold, etc.) compete naturally!
    let mut candidates: Vec<(String, String, bool, bool)> = Vec::new();
    for key in &catalog.ordered_keys {
        let entry = &catalog.faces[key];
        if !entry.embedding_allowed {
            continue;
        }
        if needs_cjk && !entry.supports_cjk {
            continue;
        }
        if needs_cjk && entry.italic {
            continue;
        }
        let item = (
            entry.family_name.clone(),
            entry.display_label.clone(),
            entry.bold,
            entry.italic,
        );
        if !candidates.contains(&item) {
            candidates.push(item);
        }
        if candidates.len() >= 32 {
            break;
        }
    }

    if candidates.is_empty() {
        return fallback_for_text(catalog, &probe_text, sample.is_bold);
    }

    let eval_dpi = ((tight_h as f64 / 18.0) * 72.0).clamp(96.0, 216.0);
    let mut best_fit = fallback_for_text(catalog, &probe_text, sample.is_bold);
    let mut best_score = -10.0f32;
    let mut best_base_footprint = target_footprint;

    for (fam, label, bold, italic) in candidates {
        let spans = vec![RichSpan {
            text: probe_text.clone(),
            font_family: fam.clone(),
            font_size_pt: 18.0,
            color: ColorRgba::BLACK,
            bold,
            italic,
        }];
        let lay = shape_paragraph(
            catalog,
            &spans,
            RectPt::new(0.0, 0.0, 1400.0, 72.0),
            1.2,
            TextAlignment::Left,
        );
        if !lay.missing_characters.is_empty() {
            continue;
        }
        let rgba = rasterize_layout_to_rgba(catalog, &lay, eval_dpi, 0.25, 7);
        let (cw, ch) = (rgba.width() as usize, rgba.height() as usize);
        if cw < 4 || ch < 4 {
            continue;
        }
        let mut cand_alpha = vec![0.0f32; cw * ch];
        let mut cx0 = cw;
        let mut cy0 = ch;
        let mut cx1 = 0usize;
        let mut cy1 = 0usize;
        for y in 0..ch {
            for x in 0..cw {
                let a = rgba.get_pixel(x as u32, y as u32).0[3] as f32 / 255.0;
                cand_alpha[y * cw + x] = a;
                if a >= 0.20 {
                    cx0 = cx0.min(x);
                    cy0 = cy0.min(y);
                    cx1 = cx1.max(x + 1);
                    cy1 = cy1.max(y + 1);
                }
            }
        }
        if cx1 <= cx0 + 2 || cy1 <= cy0 + 2 {
            continue;
        }

        let cand_aspect = (cx1 - cx0) as f32 / ((cy1 - cy0) as f32);
        let raw_h_scale = (target_aspect / cand_aspect.max(0.05)) * 100.0;
        let aspect_dev = ((raw_h_scale - 100.0).abs() / 100.0).min(1.0);
        let aspect_score = (1.0 - aspect_dev * 1.15).max(0.0);

        let cand_grid =
            resample_subrect_to_grid(&cand_alpha, cw, cx0, cy0, cx1, cy1, norm_w, norm_h);
        let cand_footprint = cand_grid.iter().filter(|&&v| v >= 0.28).count() as f32
            / (cand_grid.len().max(1) as f32);
        let sim = compute_shifted_similarity(&target_grid, &cand_grid, norm_w, norm_h);
        let total_score = 0.84 * sim + 0.16 * aspect_score;

        if total_score > best_score {
            best_score = total_score;
            best_base_footprint = cand_footprint;
            let fitted_h_scale = if (raw_h_scale - 100.0).abs() < 3.5 {
                100.0
            } else {
                raw_h_scale.clamp(84.0, 118.0)
            };
            best_fit = ScannedFontFit {
                font_family: fam,
                display_label: label,
                bold,
                italic,
                horiz_scale_pct: (fitted_h_scale * 2.0).round() * 0.5,
                stroke_weight_delta: 0.0,
                scan_realism: est_realism,
                confidence: total_score.clamp(0.20, 0.99),
            };
        }
    }

    let footprint_diff = target_footprint - best_base_footprint;
    best_fit.stroke_weight_delta = if footprint_diff.abs() < 0.020 {
        0.0
    } else {
        (footprint_diff * 3.4).clamp(-0.45, 0.90)
    };

    best_fit
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use image::{Rgb, RgbImage};

    use crate::document::{
        BlockContent, BlockEngineKind, BlockId, ColorRgba, DocumentId, DocumentSession,
        EditCapability, EditableBlock, RichSpan, ScanRepairParams, SourceAnchor,
        SynthesizedScanPatch, TextAlignment,
    };
    use crate::geometry::{ParagraphGeometry, RectPt};
    use crate::scan::{rasterize_layout_to_rgba, sample_deep_ink_and_paper};
    use crate::typography::{shape_paragraph, FontCatalog};

    fn render_synthetic_scan_crop(
        catalog: &mut FontCatalog,
        text: &str,
        family: &str,
        bold: bool,
        italic: bool,
        realism: f32,
        extra_dilate_passes: usize,
    ) -> RgbImage {
        let spans = vec![RichSpan {
            text: text.to_string(),
            font_family: family.to_string(),
            font_size_pt: 18.0,
            color: ColorRgba::rgb(26, 28, 32),
            bold,
            italic,
        }];
        let lay = shape_paragraph(
            catalog,
            &spans,
            RectPt::new(0.0, 0.0, 320.0, 48.0),
            1.2,
            TextAlignment::Left,
        );
        let mut rgba = rasterize_layout_to_rgba(catalog, &lay, 180.0, realism, 12345);
        for _ in 0..extra_dilate_passes {
            let prev = rgba.clone();
            let (w, h) = (rgba.width(), rgba.height());
            for y in 1..h.saturating_sub(1) {
                for x in 1..w.saturating_sub(1) {
                    let mut max_a = prev.get_pixel(x, y).0[3];
                    for (nx, ny) in [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)] {
                        max_a = max_a.max(prev.get_pixel(nx, ny).0[3]);
                    }
                    let mut p = *rgba.get_pixel(x, y);
                    if max_a > p.0[3] {
                        p.0 = [26, 28, 32, max_a];
                        rgba.put_pixel(x, y, p);
                    }
                }
            }
        }

        let mut crop = RgbImage::from_pixel(rgba.width() + 16, rgba.height() + 12, Rgb([246, 244, 239]));
        for y in 0..rgba.height() {
            for x in 0..rgba.width() {
                let sp = rgba.get_pixel(x, y).0;
                let a = sp[3] as f32 / 255.0;
                if a > 0.002 {
                    let dp = crop.get_pixel(x + 8, y + 6).0;
                    crop.put_pixel(
                        x + 8,
                        y + 6,
                        Rgb([
                            (dp[0] as f32 * (1.0 - a) + sp[0] as f32 * a).round() as u8,
                            (dp[1] as f32 * (1.0 - a) + sp[1] as f32 * a).round() as u8,
                            (dp[2] as f32 * (1.0 - a) + sp[2] as f32 * a).round() as u8,
                        ]),
                    );
                }
            }
        }
        crop
    }

    #[test]
    fn test_visual_font_fitter_distinguishes_cjk_and_latin_typefaces_and_optics() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);

        // 1. Distinguish Chinese sans-serif bold (`SimHei` / `Microsoft YaHei`) from serif (`SimSun`)
        let crop_hei = render_synthetic_scan_crop(
            &mut catalog,
            "结婚证内华达州认证",
            "SimHei",
            false,
            false,
            0.35,
            0,
        );
        let sample_hei = sample_deep_ink_and_paper(&crop_hei);
        let fit_hei = fit_scanned_font_and_optics(
            &mut catalog,
            &crop_hei,
            "结婚证内华达州认证",
            &sample_hei,
        );
        let hei_lower = fit_hei.font_family.to_ascii_lowercase();
        assert!(
            !hei_lower.contains("simsun") && !hei_lower.contains("fangsong"),
            "Expected sans-serif match for SimHei scan crop, but got serif: {:?}",
            fit_hei
        );

        let crop_sun = render_synthetic_scan_crop(
            &mut catalog,
            "结婚证内华达州认证",
            "SimSun",
            false,
            false,
            0.35,
            0,
        );
        let sample_sun = sample_deep_ink_and_paper(&crop_sun);
        let fit_sun = fit_scanned_font_and_optics(
            &mut catalog,
            &crop_sun,
            "结婚证内华达州认证",
            &sample_sun,
        );
        let sun_lower = fit_sun.font_family.to_ascii_lowercase();
        assert!(
            sun_lower.contains("sun") || sun_lower.contains("song"),
            "Expected SimSun/Songti serif match for SimSun scan crop, got: {:?}",
            fit_sun
        );

        // 2. Distinguish monospace typewriter (`Consolas` / `Courier New`) vs proportional sans (`Arial`)
        let crop_mono = render_synthetic_scan_crop(
            &mut catalog,
            "APOSTILLE 2026-8841",
            "Courier New",
            false,
            false,
            0.30,
            0,
        );
        let sample_mono = sample_deep_ink_and_paper(&crop_mono);
        let fit_mono = fit_scanned_font_and_optics(
            &mut catalog,
            &crop_mono,
            "APOSTILLE 2026-8841",
            &sample_mono,
        );
        let mono_lower = fit_mono.font_family.to_ascii_lowercase();
        assert!(
            mono_lower.contains("courier") || mono_lower.contains("consola"),
            "Expected monospace match for Courier New scan crop, got: {:?}",
            fit_mono
        );

        // 3. Heavy ink spread yields materially higher `stroke_weight_delta` (or bold match), and tiny/empty crops never panic!
        let crop_heavy = render_synthetic_scan_crop(
            &mut catalog,
            "重墨复印样本",
            "SimHei",
            false,
            false,
            0.85,
            2,
        );
        let sample_heavy = sample_deep_ink_and_paper(&crop_heavy);
        let fit_heavy =
            fit_scanned_font_and_optics(&mut catalog, &crop_heavy, "重墨复印样本", &sample_heavy);
        assert!(
            fit_heavy.stroke_weight_delta > 0.08,
            "Expected positive stroke_weight_delta for thickened scan strokes, got {:?}",
            fit_heavy
        );

        let tiny = RgbImage::from_pixel(2, 2, Rgb([250, 250, 250]));
        let fit_tiny =
            fit_scanned_font_and_optics(&mut catalog, &tiny, "   ", &sample_deep_ink_and_paper(&tiny));
        assert!(!fit_tiny.font_family.is_empty());

        // 4. Editing plain text on a block with a `SynthesizedScanPatch` clears the stale patch automatically!
        let r = RectPt::new(40.0, 50.0, 200.0, 80.0);
        let g = ParagraphGeometry::from_page_rect(r);
        let c0 = BlockContent::Text {
            spans: vec![RichSpan {
                text: "2024-05-01".into(),
                font_family: "SimSun".into(),
                font_size_pt: 12.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.3,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let mut sess = DocumentSession::new(
            DocumentId(901),
            b"%PDF-1.7".to_vec(),
            vec![EditableBlock {
                id: BlockId(1),
                engine: BlockEngineKind::ScannedImage,
                capability: EditCapability::ScanEditable,
                source: SourceAnchor::ScanRegion {
                    page_index: 0,
                    original_bounds: r,
                    hidden_ocr_glyph_ids: vec![],
                    ocr_confidence: 0.98,
                },
                original_content: c0.clone(),
                original_geometry: g,
                current: c0,
                geometry: g,
                scan_params: ScanRepairParams::default(),
                synthesized_patch: None,
                z_order: 1,
                dirty: false,
                version: 0,
            }],
        );
        sess.commit_block_synthesized_patch(
            BlockId(1),
            Some(SynthesizedScanPatch {
                for_plain_text: "2024-05-01".into(),
                width: 16,
                height: 8,
                rgba_pixels: Arc::from(vec![255u8; 16 * 8 * 4].into_boxed_slice()),
                provider_label: "LocalAI".into(),
            }),
        );
        assert!(sess.block(BlockId(1)).unwrap().active_synthesized_patch().is_some());

        let c1 = BlockContent::Text {
            spans: vec![RichSpan {
                text: "2026-12-26".into(),
                font_family: "SimSun".into(),
                font_size_pt: 12.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.3,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        sess.commit_block_edit(BlockId(1), c1, g, None);
        assert!(
            sess.block(BlockId(1)).unwrap().synthesized_patch.is_none(),
            "Editing plain text MUST clear stale SynthesizedScanPatch!"
        );
    }
}
