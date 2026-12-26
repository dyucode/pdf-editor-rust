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
    let non_empty_lines: Vec<&str> = recognized_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let first_line = non_empty_lines.first().copied().unwrap_or("");
    let first_line_char_len = first_line.chars().count();
    let probe_text: String = first_line.chars().take(96).collect();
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

    // Check if core neutral dark text pixels exist so overlapping red official seals don't pollute shape correlation,
    // without discarding chromatic blue-pen or colored-ink text!
    let ink_sat = sample
        .ink_color
        .r
        .max(sample.ink_color.g)
        .max(sample.ink_color.b)
        .saturating_sub(
            sample
                .ink_color
                .r
                .min(sample.ink_color.g)
                .min(sample.ink_color.b),
        );
    let mut neutral_count = 0usize;
    if ink_sat <= 38 {
        for p in crop.pixels() {
            let luma = 0.299 * p.0[0] as f32 + 0.587 * p.0[1] as f32 + 0.114 * p.0[2] as f32;
            let cmax = p.0[0].max(p.0[1]).max(p.0[2]);
            let cmin = p.0[0].min(p.0[1]).min(p.0[2]);
            if (luma - paper_luma).abs() > span * 0.55 && cmax - cmin <= 32 {
                neutral_count += 1;
            }
        }
    }
    let filter_red_stamps = ink_sat <= 38 && neutral_count >= 16;

    let mut raw_ink = vec![0.0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let p = crop.get_pixel(x as u32, y as u32).0;
            if filter_red_stamps {
                let red_excess = p[0] as i32 - (p[1].max(p[2]) as i32);
                if red_excess > 45 {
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

    // M7: If a multiline crop was supplied directly, isolate the first horizontal text band
    // so `probe_text` (line 1) is never compared against the combined multiline bounding height!
    if non_empty_lines.len() > 1 && h >= 12 {
        let mut first_ink_y = None;
        let mut band_end_y = (h / non_empty_lines.len()).clamp(6, h);
        for y in 0..h {
            let row_ink = (0..w).filter(|&x| raw_ink[y * w + x] >= 0.24).count();
            if first_ink_y.is_none() {
                if row_ink >= 2 {
                    first_ink_y = Some(y);
                }
            } else if let Some(fy) = first_ink_y {
                let min_line_h = (h / (non_empty_lines.len() * 2)).max(4);
                if y >= fy + min_line_h && row_ink <= 1 {
                    band_end_y = y + 1;
                    break;
                }
            }
        }
        for y in band_end_y.min(h)..h {
            for x in 0..w {
                raw_ink[y * w + x] = 0.0;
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

    // R2-N2: Skip visual candidate correlation when the recognized line exceeds our 96-character
    // fitting window so a truncated candidate is never stretched across a longer full-line crop!
    if first_line_char_len > probe_text.chars().count() {
        let mut fb = fallback_for_text(catalog, first_line, sample.is_bold);
        fb.scan_realism = est_realism;
        fb.confidence = 0.20;
        return fb;
    }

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

    let probe_chars = probe_text.chars().count();
    let shape_box_w = ((probe_chars.max(4) as f64) * 22.0 + 36.0).clamp(160.0, 2600.0);
    let allow_aspect_h_scale = first_line_char_len <= probe_chars;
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
            RectPt::new(0.0, 0.0, shape_box_w, 72.0),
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
            let fitted_h_scale = if !allow_aspect_h_scale || (raw_h_scale - 100.0).abs() < 3.5 {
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

    #[test]
    fn test_codex_review_horiz_scale_positions_long_line_fit_and_baseline_dirty_restore() {
        use crate::scan::composite::render_scan_edits_preview_with_atlas_blocks;
        use crate::scan::{rasterize_layout_with_optics, sample_deep_ink_and_paper};

        let mut cat = FontCatalog::load_essential_system_fonts(None);

        // 1. M8: Horizontal scaling (`horiz_scale_pct = 120%`) must scale glyph origins/advances
        // as well as individual glyph bitmaps so adjacent characters expand cleanly without colliding!
        let spans = vec![RichSpan {
            text: "1234567890".into(),
            font_family: "Arial".into(),
            font_size_pt: 18.0,
            color: ColorRgba::BLACK,
            bold: false,
            italic: false,
        }];
        let lay = shape_paragraph(
            &mut cat,
            &spans,
            RectPt::new(0.0, 0.0, 400.0, 40.0),
            1.2,
            TextAlignment::Left,
        );
        let measure_ink_span_x = |rgba: &image::RgbaImage| -> u32 {
            let mut min_x = rgba.width();
            let mut max_x = 0u32;
            for y in 0..rgba.height() {
                for x in 0..rgba.width() {
                    if rgba.get_pixel(x, y).0[3] > 32 {
                        min_x = min_x.min(x);
                        max_x = max_x.max(x + 1);
                    }
                }
            }
            max_x.saturating_sub(min_x)
        };
        let r100 = rasterize_layout_with_optics(
            &mut cat,
            &lay,
            144.0,
            &ScanRepairParams {
                horiz_scale_pct: 100.0,
                scan_realism: 0.0,
                ..Default::default()
            },
            1024,
            None,
        );
        let r120 = rasterize_layout_with_optics(
            &mut cat,
            &lay,
            144.0,
            &ScanRepairParams {
                horiz_scale_pct: 120.0,
                scan_realism: 0.0,
                ..Default::default()
            },
            1024,
            None,
        );
        let span_100 = measure_ink_span_x(&r100.image);
        let span_120 = measure_ink_span_x(&r120.image);
        assert!(
            span_120 as f64 >= span_100 as f64 * 1.14,
            "M8 regression: 120% horizontal scale did not scale glyph positions (span_100={span_100}, span_120={span_120})"
        );

        // 2. M7 & N4: 35-char serial number at 100% natural width must NOT bias `horiz_scale_pct` to 118%,
        // and blurred crop must yield higher `scan_realism` than sharp crop!
        let long_serial = "CERT-2026-NV-88492011-AX9930-004218";
        let serial_spans = vec![RichSpan {
            text: long_serial.into(),
            font_family: "Arial".into(),
            font_size_pt: 16.0,
            color: ColorRgba::rgb(24, 24, 26),
            bold: false,
            italic: false,
        }];
        let serial_lay = shape_paragraph(
            &mut cat,
            &serial_spans,
            RectPt::new(0.0, 0.0, 1200.0, 48.0),
            1.2,
            TextAlignment::Left,
        );
        let sharp_rgba = rasterize_layout_to_rgba(&mut cat, &serial_lay, 150.0, 0.0, 1);
        let mut sharp_rgb = RgbImage::from_pixel(
            sharp_rgba.width() + 20,
            sharp_rgba.height() + 16,
            Rgb([246, 245, 241]),
        );
        for y in 0..sharp_rgba.height() {
            for x in 0..sharp_rgba.width() {
                let p = sharp_rgba.get_pixel(x, y).0;
                let a = p[3] as f32 / 255.0;
                if a > 0.01 {
                    let bg = sharp_rgb.get_pixel(x + 10, y + 8).0;
                    sharp_rgb.put_pixel(
                        x + 10,
                        y + 8,
                        Rgb([
                            (bg[0] as f32 * (1.0 - a) + p[0] as f32 * a).round() as u8,
                            (bg[1] as f32 * (1.0 - a) + p[1] as f32 * a).round() as u8,
                            (bg[2] as f32 * (1.0 - a) + p[2] as f32 * a).round() as u8,
                        ]),
                    );
                }
            }
        }
        let sample_sharp = sample_deep_ink_and_paper(&sharp_rgb);
        let fit_sharp =
            fit_scanned_font_and_optics(&mut cat, &sharp_rgb, long_serial, &sample_sharp);
        assert!(
            (93.0..=107.0).contains(&fit_sharp.horiz_scale_pct),
            "M7 regression: long serial number biased horiz_scale_pct to {}",
            fit_sharp.horiz_scale_pct
        );

        let blurred_rgb = image::imageops::blur(&sharp_rgb, 1.05);
        let sample_blur = sample_deep_ink_and_paper(&blurred_rgb);
        let fit_blur =
            fit_scanned_font_and_optics(&mut cat, &blurred_rgb, long_serial, &sample_blur);
        assert!(
            fit_blur.scan_realism > fit_sharp.scan_realism + 0.04,
            "N4 regression: blurred crop realism ({}) was not measurably higher than sharp crop ({})",
            fit_blur.scan_realism,
            fit_sharp.scan_realism
        );

        // 3. M9: Restoring original OCR text with its initial non-default fitted `ScanRepairParams`
        // must restore `dirty == false` so the original untouched scan is preserved!
        let r = RectPt::new(40.0, 80.0, 180.0, 102.0);
        let g = ParagraphGeometry::from_page_rect(r);
        let orig_content = BlockContent::Text {
            spans: vec![RichSpan {
                text: "2024-05-18".into(),
                font_family: "Arial".into(),
                font_size_pt: 14.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.25,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let fitted_params = ScanRepairParams {
            scan_realism: 0.44,
            horiz_scale_pct: 96.0,
            stroke_weight_delta: 0.12,
            ..Default::default()
        };
        let mut sess = DocumentSession::new(
            DocumentId(902),
            b"%PDF-1.7".to_vec(),
            vec![EditableBlock {
                id: BlockId(1),
                engine: BlockEngineKind::ScannedImage,
                capability: EditCapability::ScanEditable,
                source: SourceAnchor::ScanRegion {
                    page_index: 0,
                    original_bounds: r,
                    hidden_ocr_glyph_ids: vec![],
                    ocr_confidence: 0.96,
                },
                original_content: orig_content.clone(),
                original_geometry: g,
                current: orig_content.clone(),
                geometry: g,
                scan_params: fitted_params,
                synthesized_patch: None,
                z_order: 1,
                dirty: false,
                version: 0,
            }],
        );
        let edited_content = BlockContent::Text {
            spans: vec![RichSpan {
                text: "2026-12-26".into(),
                font_family: "Arial".into(),
                font_size_pt: 14.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.25,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        sess.commit_block_edit(BlockId(1), edited_content, g, Some(fitted_params));
        assert!(sess.block(BlockId(1)).unwrap().dirty);
        sess.commit_block_edit(BlockId(1), orig_content.clone(), g, Some(fitted_params));
        assert!(
            !sess.block(BlockId(1)).unwrap().dirty,
            "M9 regression: restoring original OCR text with its baseline fitted scan_params left block dirty!"
        );

        // 4. N4: End-to-end `prefer_same_page_glyphs` rendering from an UNEDITED sibling block
        // (with NO SynthesizedScanPatch bypassing the atlas compositor!)
        let mut page_rgb = RgbImage::from_pixel(400, 200, Rgb([248, 247, 243]));
        let blue_spans = vec![RichSpan {
            text: "2024".into(),
            font_family: "Arial".into(),
            font_size_pt: 18.0,
            color: ColorRgba::rgb(16, 48, 175),
            bold: true,
            italic: false,
        }];
        let blue_lay = shape_paragraph(
            &mut cat,
            &blue_spans,
            RectPt::new(0.0, 0.0, 120.0, 28.0),
            1.2,
            TextAlignment::Left,
        );
        let blue_rgba = rasterize_layout_to_rgba(&mut cat, &blue_lay, 144.0, 0.0, 1);
        for y in 0..blue_rgba.height() {
            for x in 0..blue_rgba.width() {
                let p = blue_rgba.get_pixel(x, y).0;
                let a = p[3] as f32 / 255.0;
                if a > 0.02 && x + 40 < 400 && y + 30 < 200 {
                    let bg = page_rgb.get_pixel(x + 40, y + 30).0;
                    page_rgb.put_pixel(
                        x + 40,
                        y + 30,
                        Rgb([
                            (bg[0] as f32 * (1.0 - a) + p[0] as f32 * a).round() as u8,
                            (bg[1] as f32 * (1.0 - a) + p[1] as f32 * a).round() as u8,
                            (bg[2] as f32 * (1.0 - a) + p[2] as f32 * a).round() as u8,
                        ]),
                    );
                }
            }
        }
        let sibling_rect = RectPt::new(18.0, 13.0, 90.0, 42.0);
        let sibling_blk = EditableBlock {
            id: BlockId(10),
            engine: BlockEngineKind::ScannedImage,
            capability: EditCapability::ScanEditable,
            source: SourceAnchor::ScanRegion {
                page_index: 0,
                original_bounds: sibling_rect,
                hidden_ocr_glyph_ids: vec![],
                ocr_confidence: 0.99,
            },
            original_content: BlockContent::Text {
                spans: blue_spans,
                line_height_factor: 1.2,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            original_geometry: ParagraphGeometry::from_page_rect(sibling_rect),
            current: BlockContent::Text {
                spans: vec![RichSpan {
                    text: "2024".into(),
                    font_family: "Arial".into(),
                    font_size_pt: 18.0,
                    color: ColorRgba::BLACK,
                    bold: true,
                    italic: false,
                }],
                line_height_factor: 1.2,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            geometry: ParagraphGeometry::from_page_rect(sibling_rect),
            scan_params: ScanRepairParams::default(),
            synthesized_patch: None,
            z_order: 1,
            dirty: false,
            version: 0,
        };
        let target_rect = RectPt::new(20.0, 55.0, 100.0, 82.0);
        let target_spans = vec![RichSpan {
            text: "2420".into(),
            font_family: "Arial".into(),
            font_size_pt: 18.0,
            color: ColorRgba::BLACK,
            bold: false,
            italic: false,
        }];
        let target_lay = shape_paragraph(
            &mut cat,
            &target_spans,
            RectPt::new(0.0, 0.0, 80.0, 27.0),
            1.2,
            TextAlignment::Left,
        );
        let edited_blk = EditableBlock {
            id: BlockId(11),
            engine: BlockEngineKind::ScannedImage,
            capability: EditCapability::ScanEditable,
            source: SourceAnchor::Inserted { page_index: 0 },
            original_content: BlockContent::Deleted,
            original_geometry: ParagraphGeometry::from_page_rect(target_rect),
            current: BlockContent::Text {
                spans: target_spans,
                line_height_factor: 1.2,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            geometry: ParagraphGeometry::from_page_rect(target_rect),
            scan_params: ScanRepairParams {
                prefer_same_page_glyphs: true,
                scan_realism: 0.0,
                ..Default::default()
            },
            synthesized_patch: None,
            z_order: 2,
            dirty: true,
            version: 1,
        };
        let rendered = render_scan_edits_preview_with_atlas_blocks(
            &page_rgb,
            200.0,
            100.0,
            &[(&edited_blk, Some(&target_lay))],
            &[&sibling_blk, &edited_blk],
            &mut cat,
        );
        let mut blue_ink_count = 0usize;
        for y in 110..170 {
            for x in 40..190 {
                let p = rendered.get_pixel(x, y).0;
                if p[2] > p[0].saturating_add(55) && p[0] < 120 {
                    blue_ink_count += 1;
                }
            }
        }
        assert!(
            blue_ink_count >= 12,
            "Expected authentic blue pixels stamped from unedited sibling block via PageGlyphAtlas, got {blue_ink_count}"
        );
    }

    #[test]
    fn test_codex_r2_over_96_char_line_falls_back_conservatively() {
        use crate::scan::{rasterize_layout_with_optics, sample_deep_ink_and_paper};

        let mut cat = FontCatalog::load_essential_system_fonts(None);
        let short_spans = vec![RichSpan {
            text: "HEAVY123".into(),
            font_family: "Arial".into(),
            font_size_pt: 20.0,
            color: ColorRgba::BLACK,
            bold: true,
            italic: false,
        }];
        let short_lay = shape_paragraph(
            &mut cat,
            &short_spans,
            RectPt::new(0.0, 0.0, 220.0, 40.0),
            1.2,
            TextAlignment::Left,
        );
        let rgba = rasterize_layout_with_optics(
            &mut cat,
            &short_lay,
            150.0,
            &ScanRepairParams {
                stroke_weight_delta: 0.75,
                scan_realism: 0.2,
                ..Default::default()
            },
            1024,
            None,
        )
        .image;
        let mut crop = RgbImage::from_pixel(rgba.width() + 12, rgba.height() + 12, Rgb([248, 248, 245]));
        for y in 0..rgba.height() {
            for x in 0..rgba.width() {
                let p = rgba.get_pixel(x, y).0;
                if p[3] > 30 {
                    crop.put_pixel(x + 6, y + 6, Rgb([18, 18, 20]));
                }
            }
        }
        let sample = sample_deep_ink_and_paper(&crop);
        let overlong_text = "A1B2C3D4-".repeat(16); // 144 chars > 96-char fitting window
        let fit = fit_scanned_font_and_optics(&mut cat, &crop, &overlong_text, &sample);
        assert_eq!(
            fit.horiz_scale_pct, 100.0,
            "R2-N2: >96-char line must conservatively keep 100% horiz_scale_pct"
        );
        assert_eq!(
            fit.stroke_weight_delta, 0.0,
            "R2-N2: >96-char line must conservatively skip mismatched stroke_weight_delta fitting, got {}",
            fit.stroke_weight_delta
        );
        assert!(
            fit.confidence <= 0.21,
            "R2-N2: >96-char line must report conservative fallback confidence (<=0.20), got {}",
            fit.confidence
        );
    }
}
