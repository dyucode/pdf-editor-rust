use std::collections::HashMap;

use image::{GenericImageView, RgbImage, Rgba, RgbaImage};
use lopdf::Document;

use crate::content::interpreter::extract_page_box_spec;
use crate::content::xobjects::resolve_page_object_id;
use crate::document::{EditableBlock, SourceAnchor};
use crate::geometry::{PageViewportTransform, RectPt, ScreenPoint};
use crate::rendering::PageRenderer;
use crate::Result;

use super::mask::sample_deep_ink_and_paper;

/// Canonical resolution shared identically between desktop live preview and PDF export so pixel-space
/// character segmentation & gap-merging thresholds produce identical template sets (fixes R2-M6).
pub const CANONICAL_GLYPH_ATLAS_DPI: f32 = 216.0;

#[derive(Debug, Clone)]
pub struct AuthenticGlyphTemplate {
    pub ch: char,
    pub rgba: RgbaImage,
    /// Visual height relative to full line ink height (`0.10..=1.08`).
    pub rel_height: f32,
    /// Vertical lift of glyph bottom above line baseline (`0.0` for baseline digits/letters, `~0.38` for hyphens).
    pub rel_bottom_lift: f32,
    pub quality_score: f32,
}

#[derive(Debug, Clone, Default)]
pub struct PageGlyphAtlas {
    pub generation: u64,
    templates: HashMap<char, AuthenticGlyphTemplate>,
}

impl PageGlyphAtlas {
    pub fn is_empty(&self) -> bool {
        self.templates.is_empty()
    }

    pub fn len(&self) -> usize {
        self.templates.len()
    }

    pub fn get(&self, ch: char) -> Option<&AuthenticGlyphTemplate> {
        self.templates.get(&ch)
    }

    pub fn extract_from_page(
        source_rgb: &RgbImage,
        page_w_pt: f64,
        page_h_pt: f64,
        blocks: &[&EditableBlock],
    ) -> Self {
        let mut atlas = Self::default();
        let (iw, ih) = (source_rgb.width(), source_rgb.height());
        if iw < 8 || ih < 8 {
            return atlas;
        }
        let sx = iw as f64 / page_w_pt.max(1.0);
        let sy = ih as f64 / page_h_pt.max(1.0);
        let page_domain = RectPt::new(0.0, 0.0, page_w_pt.max(1.0), page_h_pt.max(1.0));

        for blk in blocks {
            let SourceAnchor::ScanRegion {
                original_bounds,
                ocr_confidence,
                ..
            } = &blk.source
            else {
                continue;
            };
            if *ocr_confidence < 0.78 {
                continue;
            }
            let orig_txt = blk.original_content.plain_text();
            if orig_txt.contains('\n') {
                continue;
            }
            let chars: Vec<char> = orig_txt.chars().filter(|c| !c.is_whitespace()).collect();
            if chars.is_empty() || chars.len() > 48 {
                continue;
            }
            let Some(ob) = original_bounds.intersection(&page_domain) else {
                continue;
            };
            let ix0 = ((ob.x0 * sx).floor().max(0.0) as u32).min(iw - 1);
            let iy0 = ((ob.y0 * sy).floor().max(0.0) as u32).min(ih - 1);
            let ix1 = ((ob.x1 * sx).ceil().max((ix0 + 1) as f64) as u32).min(iw);
            let iy1 = ((ob.y1 * sy).ceil().max((iy0 + 1) as f64) as u32).min(ih);
            if ix1 <= ix0 + 6 || iy1 <= iy0 + 5 {
                continue;
            }

            let crop = source_rgb.view(ix0, iy0, ix1 - ix0, iy1 - iy0).to_image();
            let sample = sample_deep_ink_and_paper(&crop);
            let (cw, ch) = (crop.width() as usize, crop.height() as usize);
            let paper_luma = 0.299 * sample.paper_color.r as f32
                + 0.587 * sample.paper_color.g as f32
                + 0.114 * sample.paper_color.b as f32;
            let ink_luma = 0.299 * sample.ink_color.r as f32
                + 0.587 * sample.ink_color.g as f32
                + 0.114 * sample.ink_color.b as f32;
            let span = (paper_luma - ink_luma).abs().max(28.0);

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
            let mut neutral_hits = 0usize;
            if ink_sat <= 38 {
                for p in crop.pixels() {
                    let luma =
                        0.299 * p.0[0] as f32 + 0.587 * p.0[1] as f32 + 0.114 * p.0[2] as f32;
                    let cmax = p.0[0].max(p.0[1]).max(p.0[2]);
                    let cmin = p.0[0].min(p.0[1]).min(p.0[2]);
                    if (luma - paper_luma).abs() > span * 0.55 && cmax - cmin <= 32 {
                        neutral_hits += 1;
                    }
                }
            }
            let filter_red_stamps = ink_sat <= 38 && neutral_hits >= 16;

            let mut alpha_map = vec![0.0f32; cw * ch];
            for y in 0..ch {
                for x in 0..cw {
                    let p = crop.get_pixel(x as u32, y as u32).0;
                    if filter_red_stamps {
                        // Suppress overlapping bright red official seal ink while preserving blue/black/colored pen text!
                        let red_excess = p[0] as i32 - (p[1].max(p[2]) as i32);
                        if red_excess > 45 {
                            continue;
                        }
                    }
                    let luma = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
                    let color_dist = ((p[0] as f32 - sample.paper_color.r as f32).abs()
                        + (p[1] as f32 - sample.paper_color.g as f32).abs()
                        + (p[2] as f32 - sample.paper_color.b as f32).abs())
                        / 3.0;
                    let norm = (((luma - paper_luma).abs().max(color_dist * 0.85)) / span)
                        .clamp(0.0, 1.0);
                    if norm > 0.08 {
                        alpha_map[y * cw + x] = norm;
                    }
                }
            }

            // Suppress full-width thin horizontal border lines
            if cw >= 20 && ch >= 10 {
                for y in 0..ch {
                    let active = (0..cw).filter(|&x| alpha_map[y * cw + x] > 0.35).count();
                    if active * 100 >= cw * 78 {
                        let quiet_up = y >= 3
                            && (0..cw)
                                .filter(|&x| alpha_map[(y - 3) * cw + x] > 0.30)
                                .count()
                                * 100
                                < cw * 25;
                        let quiet_dn = y + 3 < ch
                            && (0..cw)
                                .filter(|&x| alpha_map[(y + 3) * cw + x] > 0.30)
                                .count()
                                * 100
                                < cw * 25;
                        if quiet_up || quiet_dn {
                            for x in 0..cw {
                                alpha_map[y * cw + x] = 0.0;
                            }
                        }
                    }
                }
            }

            let mut line_y0 = ch;
            let mut line_y1 = 0usize;
            for y in 0..ch {
                for x in 0..cw {
                    if alpha_map[y * cw + x] >= 0.24 {
                        line_y0 = line_y0.min(y);
                        line_y1 = line_y1.max(y + 1);
                    }
                }
            }
            if line_y1 <= line_y0 + 3 {
                continue;
            }
            let line_h = (line_y1 - line_y0) as f32;

            let mut runs: Vec<(usize, usize)> = Vec::new();
            let mut run_start: Option<usize> = None;
            for x in 0..=cw {
                let active = x < cw
                    && (line_y0..line_y1).any(|y| alpha_map[y * cw + x] >= 0.22);
                if active && run_start.is_none() {
                    run_start = Some(x);
                } else if !active {
                    if let Some(s) = run_start {
                        if x > s {
                            runs.push((s, x));
                        }
                    }
                    run_start = None;
                }
            }

            // Merge 1px internal micro-gaps if total segments slightly exceed expected char count
            while runs.len() > chars.len() {
                let mut best_idx = None;
                let mut best_combined_w = usize::MAX;
                for i in 0..runs.len().saturating_sub(1) {
                    let gap = runs[i + 1].0.saturating_sub(runs[i].1);
                    let combined_w = runs[i + 1].1 - runs[i].0;
                    if gap <= 1
                        && (combined_w as f32) <= line_h * 1.15
                        && combined_w < best_combined_w
                    {
                        best_combined_w = combined_w;
                        best_idx = Some(i);
                    }
                }
                if let Some(i) = best_idx {
                    runs[i].1 = runs[i + 1].1;
                    runs.remove(i + 1);
                } else {
                    break;
                }
            }

            // Strict safety check: only index templates when segmented run count matches character count 1:1!
            if runs.len() != chars.len() {
                continue;
            }

            for (&ch_code, &(rx0, rx1)) in chars.iter().zip(runs.iter()) {
                let mut cy0 = line_y1;
                let mut cy1 = line_y0;
                for y in line_y0..line_y1 {
                    for x in rx0..rx1 {
                        if alpha_map[y * cw + x] >= 0.18 {
                            cy0 = cy0.min(y);
                            cy1 = cy1.max(y + 1);
                        }
                    }
                }
                if cy1 <= cy0 || rx1 <= rx0 {
                    continue;
                }
                let gw = (rx1 - rx0) as u32;
                let gh = (cy1 - cy0) as u32;
                let mut rgba = RgbaImage::new(gw, gh);
                for yy in 0..gh {
                    for xx in 0..gw {
                        let sx_px = rx0 + xx as usize;
                        let sy_px = cy0 + yy as usize;
                        let raw_a = alpha_map[sy_px * cw + sx_px];
                        let smooth_a = ((raw_a - 0.06) / 0.86).clamp(0.0, 1.0);
                        let p = crop.get_pixel(sx_px as u32, sy_px as u32).0;
                        rgba.put_pixel(
                            xx,
                            yy,
                            Rgba([p[0], p[1], p[2], (smooth_a * 255.0).round() as u8]),
                        );
                    }
                }

                let rel_height = (gh as f32 / line_h).clamp(0.10, 1.08);
                let rel_bottom_lift =
                    ((line_y1 as isize - cy1 as isize) as f32 / line_h).clamp(-0.30, 0.75);
                let quality = *ocr_confidence * (line_h.min(36.0) / 36.0);

                let replace = atlas
                    .templates
                    .get(&ch_code)
                    .map(|old| quality > old.quality_score)
                    .unwrap_or(true);
                if replace {
                    atlas.templates.insert(
                        ch_code,
                        AuthenticGlyphTemplate {
                            ch: ch_code,
                            rgba,
                            rel_height,
                            rel_bottom_lift,
                            quality_score: quality,
                        },
                    );
                }
            }
        }

        atlas
    }
}

pub fn extract_canonical_page_glyph_atlas_from_pdf(
    source_pdf_bytes: &[u8],
    page_index: u32,
    blocks: &[&EditableBlock],
    generation: u64,
) -> Result<PageGlyphAtlas> {
    if blocks.is_empty() {
        return Ok(PageGlyphAtlas {
            generation,
            templates: HashMap::new(),
        });
    }
    let doc = Document::load_mem(source_pdf_bytes)
        .map_err(|e| crate::PdfCoreError::Parse(format!("Load PDF for canonical atlas failed: {e}")))?;
    let page_id = resolve_page_object_id(&doc, page_index)?;
    let spec = extract_page_box_spec(&doc, page_id);
    let vp = PageViewportTransform {
        spec,
        page_origin_screen: ScreenPoint::new(0.0, 0.0),
        zoom: 1.0,
        pixels_per_point: 1.0,
    };
    let (pw_pt, ph_pt) = vp.page_dimensions_pt();
    let bmp = PageRenderer::render_full_page_pdf_bytes(
        source_pdf_bytes,
        page_index,
        CANONICAL_GLYPH_ATLAS_DPI,
    )?;
    let rgb = bmp.to_rgb_image();
    let mut atlas = PageGlyphAtlas::extract_from_page(&rgb, pw_pt, ph_pt, blocks);
    atlas.generation = generation;
    Ok(atlas)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use image::{Rgb, RgbImage};
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    use crate::document::{
        BlockContent, BlockEngineKind, BlockId, ColorRgba, DocumentId, DocumentSession,
        EditCapability, EditableBlock, RichSpan, ScanRepairParams, SourceAnchor,
        SynthesizedScanPatch, TextAlignment,
    };
    use crate::export::materialize_revision;
    use crate::geometry::{ParagraphGeometry, RectPt};
    use crate::rendering::PageRenderer;
    use crate::scan::rasterize_layout_to_rgba;
    use crate::typography::{shape_paragraph, FontCatalog};

    #[test]
    fn test_same_page_glyph_atlas_extracts_authentic_digits_and_compositor_supports_ai_patch() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let mut page_rgb = RgbImage::from_pixel(600, 300, Rgb([246, 244, 239]));

        // Render spaced date/serial line `"2024-05-18"` in Courier New at pixel (40, 50)
        let src_spans = vec![RichSpan {
            text: "2024-05-18".into(),
            font_family: "Courier New".into(),
            font_size_pt: 18.0,
            color: ColorRgba::rgb(24, 26, 30),
            bold: false,
            italic: false,
        }];
        let src_lay = shape_paragraph(
            &mut catalog,
            &src_spans,
            RectPt::new(0.0, 0.0, 260.0, 44.0),
            1.2,
            TextAlignment::Left,
        );
        let src_rgba = rasterize_layout_to_rgba(&mut catalog, &src_lay, 144.0, 0.25, 11);
        for y in 0..src_rgba.height() {
            for x in 0..src_rgba.width() {
                let sp = src_rgba.get_pixel(x, y).0;
                let a = sp[3] as f32 / 255.0;
                if a > 0.002 {
                    let dp = page_rgb.get_pixel(40 + x, 50 + y).0;
                    page_rgb.put_pixel(
                        40 + x,
                        50 + y,
                        Rgb([
                            (dp[0] as f32 * (1.0 - a) + sp[0] as f32 * a).round() as u8,
                            (dp[1] as f32 * (1.0 - a) + sp[1] as f32 * a).round() as u8,
                            (dp[2] as f32 * (1.0 - a) + sp[2] as f32 * a).round() as u8,
                        ]),
                    );
                }
            }
        }

        // Page dimensions 300 x 150 pt (at 144 DPI = 2 px/pt -> box (20..150, 25..47) pt)
        let orig_rect = RectPt::new(18.0, 23.0, 155.0, 49.0);
        let orig_geom = ParagraphGeometry::from_page_rect(orig_rect);
        let orig_content = BlockContent::Text {
            spans: src_spans,
            line_height_factor: 1.2,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let edited_content = BlockContent::Text {
            spans: vec![RichSpan {
                // Reuses authentic digits 2,0,4,5,8,1,'-' AND gracefully falls back to font for unseen '9'!
                text: "2025-08-19".into(),
                font_family: "Courier New".into(),
                font_size_pt: 18.0,
                color: ColorRgba::rgb(24, 26, 30),
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.2,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let blk = EditableBlock {
            id: BlockId(1),
            engine: BlockEngineKind::ScannedImage,
            capability: EditCapability::ScanEditable,
            source: SourceAnchor::ScanRegion {
                page_index: 0,
                original_bounds: orig_rect,
                hidden_ocr_glyph_ids: vec![],
                ocr_confidence: 0.96,
            },
            original_content: orig_content,
            original_geometry: orig_geom,
            current: edited_content,
            geometry: orig_geom,
            scan_params: ScanRepairParams {
                prefer_same_page_glyphs: true,
                ..Default::default()
            },
            synthesized_patch: None,
            z_order: 1,
            dirty: true,
            version: 1,
        };

        let atlas = PageGlyphAtlas::extract_from_page(&page_rgb, 300.0, 150.0, &[&blk]);
        assert!(
            atlas.get('2').is_some() && atlas.get('8').is_some() && atlas.get('-').is_some(),
            "Expected PageGlyphAtlas to extract authentic '2', '8', and '-' templates from scan line, len={}",
            atlas.len()
        );
        let hyphen = atlas.get('-').unwrap();
        assert!(
            hyphen.rel_height < 0.45,
            "Hyphen '-' template should preserve compact relative height (< 0.45), got {}",
            hyphen.rel_height
        );

        // 2. Verify SynthesizedScanPatch overrides compositing (even with opaque patch feathered onto page)
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let im_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 600, "Height" => 300,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
            },
            page_rgb.as_raw().clone(),
        ));
        let res_id = doc.add_object(dictionary! { "XObject" => dictionary! { "Im0" => im_id } });
        let c_id = doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("q", vec![]),
                    Operation::new("cm", vec![300.into(), 0.into(), 0.into(), 150.into(), 0.into(), 0.into()]),
                    Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
                    Operation::new("Q", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let p_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 300.into(), 150.into()],
            "Resources" => res_id, "Contents" => c_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![p_id.into()], "Count" => 1 }),
        );
        let cat_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat_id);
        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();

        // Create a distinct blue ink SynthesizedScanPatch (`RGB(20, 60, 210)`)
        let (pw, ph) = (80u32, 24u32);
        let mut patch_rgba = vec![0u8; (pw * ph * 4) as usize];
        for y in 6..18 {
            for x in 10..70 {
                let idx = ((y * pw + x) * 4) as usize;
                patch_rgba[idx] = 20;
                patch_rgba[idx + 1] = 60;
                patch_rgba[idx + 2] = 210;
                patch_rgba[idx + 3] = 255;
            }
        }
        let mut ai_blk = blk.clone();
        ai_blk.synthesized_patch = Some(SynthesizedScanPatch {
            for_plain_text: "2025-08-19".into(),
            width: pw,
            height: ph,
            rgba_pixels: Arc::from(patch_rgba.into_boxed_slice()),
            provider_label: "MockAI".into(),
        });
        let sess = DocumentSession::new(DocumentId(902), pdf_bytes, vec![ai_blk]);
        let saved = materialize_revision(&sess, sess.current_revision(), &mut catalog, None).unwrap();
        let bmp = PageRenderer::render_full_page_pdf_bytes(&saved, 0, 72.0).unwrap();
        let mut blue_px = 0usize;
        for y in 25..46 {
            for x in 25..130 {
                let idx = ((y * bmp.width + x) * 4) as usize;
                if bmp.pixels[idx + 2] > 160 && bmp.pixels[idx] < 70 {
                    blue_px += 1;
                }
            }
        }
        assert!(
            blue_px > 40,
            "Expected AI SynthesizedScanPatch blue ink pixels in materialized PDF, got {blue_px}"
        );

        // 3. R3-M2: Committed/saved revisions using `prefer_same_page_glyphs` MUST freeze their
        // eligible atlas source set so subsequent background/manual OCR discovery cannot silently
        // alter the materialized pixels of an already-committed revision!
        let mut page_rgb2 = RgbImage::from_pixel(600, 300, Rgb([246, 244, 239]));
        let nine_spans = vec![RichSpan {
            text: "9999".into(),
            font_family: "Arial".into(),
            font_size_pt: 20.0,
            color: ColorRgba::rgb(15, 45, 195), // distinct blue '9' on scan!
            bold: true,
            italic: false,
        }];
        let nine_lay = shape_paragraph(
            &mut catalog,
            &nine_spans,
            RectPt::new(0.0, 0.0, 120.0, 32.0),
            1.2,
            TextAlignment::Left,
        );
        let nine_rgba = rasterize_layout_to_rgba(&mut catalog, &nine_lay, 144.0, 0.0, 1);
        for y in 0..nine_rgba.height() {
            for x in 0..nine_rgba.width() {
                let p = nine_rgba.get_pixel(x, y).0;
                let a = p[3] as f32 / 255.0;
                if a > 0.02 && x + 60 < 600 && y + 180 < 300 {
                    let bg = page_rgb2.get_pixel(x + 60, y + 180).0;
                    page_rgb2.put_pixel(
                        x + 60,
                        y + 180,
                        Rgb([
                            (bg[0] as f32 * (1.0 - a) + p[0] as f32 * a).round() as u8,
                            (bg[1] as f32 * (1.0 - a) + p[1] as f32 * a).round() as u8,
                            (bg[2] as f32 * (1.0 - a) + p[2] as f32 * a).round() as u8,
                        ]),
                    );
                }
            }
        }
        let mut doc2 = Document::with_version("1.7");
        let pages_id2 = doc2.new_object_id();
        let im_id2 = doc2.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 600, "Height" => 300,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
            },
            page_rgb2.as_raw().clone(),
        ));
        let res_id2 = doc2.add_object(dictionary! { "XObject" => dictionary! { "Im0" => im_id2 } });
        let c_id2 = doc2.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("q", vec![]),
                    Operation::new("cm", vec![300.into(), 0.into(), 0.into(), 150.into(), 0.into(), 0.into()]),
                    Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
                    Operation::new("Q", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let p_id2 = doc2.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id2,
            "MediaBox" => vec![0.into(), 0.into(), 300.into(), 150.into()],
            "Resources" => res_id2, "Contents" => c_id2,
        });
        doc2.objects.insert(
            pages_id2,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![p_id2.into()], "Count" => 1 }),
        );
        let cat_id2 = doc2.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id2 });
        doc2.trailer.set("Root", cat_id2);
        let mut pdf_bytes2 = Vec::new();
        doc2.save_to(&mut pdf_bytes2).unwrap();

        let edit_rect = RectPt::new(30.0, 20.0, 120.0, 48.0);
        let edit_geom = ParagraphGeometry::from_page_rect(edit_rect);
        let orig_txt_content = BlockContent::Text {
            spans: vec![RichSpan {
                text: "1111".into(),
                font_family: "Arial".into(),
                font_size_pt: 18.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.2,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let mut sess2 = DocumentSession::new(
            DocumentId(903),
            pdf_bytes2,
            vec![EditableBlock {
                id: BlockId(1),
                engine: BlockEngineKind::ScannedImage,
                capability: EditCapability::ScanEditable,
                source: SourceAnchor::ScanRegion {
                    page_index: 0,
                    original_bounds: edit_rect,
                    hidden_ocr_glyph_ids: vec![],
                    ocr_confidence: 0.98,
                },
                original_content: orig_txt_content.clone(),
                original_geometry: edit_geom,
                current: orig_txt_content,
                geometry: edit_geom,
                scan_params: ScanRepairParams::default(),
                synthesized_patch: None,
                z_order: 1,
                dirty: false,
                version: 0,
            }],
        );
        // Commit edit "99" with `prefer_same_page_glyphs = true` BEFORE '9' exists in OCR blocks!
        let rev1 = sess2
            .commit_block_edit(
                BlockId(1),
                BlockContent::Text {
                    spans: vec![RichSpan {
                        text: "99".into(),
                        font_family: "Arial".into(),
                        font_size_pt: 18.0,
                        color: ColorRgba::BLACK,
                        bold: false,
                        italic: false,
                    }],
                    line_height_factor: 1.2,
                    alignment: TextAlignment::Left,
                    auto_shrink: false,
                },
                edit_geom,
                Some(ScanRepairParams {
                    prefer_same_page_glyphs: true,
                    scan_realism: 0.0,
                    ..Default::default()
                }),
            )
            .unwrap();
        sess2.mark_saved(rev1);
        let bytes_before_ocr = materialize_revision(&sess2, rev1, &mut catalog, None).unwrap();

        // Now register a newly recognized OCR block containing blue "9999" WITHOUT creating a new revision!
        let nine_rect = RectPt::new(28.0, 86.0, 95.0, 112.0);
        sess2.register_unedited_scan_region_block(EditableBlock {
            id: BlockId(0),
            engine: BlockEngineKind::ScannedImage,
            capability: EditCapability::ScanEditable,
            source: SourceAnchor::ScanRegion {
                page_index: 0,
                original_bounds: nine_rect,
                hidden_ocr_glyph_ids: vec![],
                ocr_confidence: 0.99,
            },
            original_content: BlockContent::Text {
                spans: nine_spans.clone(),
                line_height_factor: 1.2,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            original_geometry: ParagraphGeometry::from_page_rect(nine_rect),
            current: BlockContent::Text {
                spans: nine_spans,
                line_height_factor: 1.2,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            geometry: ParagraphGeometry::from_page_rect(nine_rect),
            scan_params: ScanRepairParams::default(),
            synthesized_patch: None,
            z_order: 2,
            dirty: false,
            version: 0,
        });
        let bytes_after_ocr = materialize_revision(&sess2, rev1, &mut catalog, None).unwrap();
        assert_eq!(
            bytes_before_ocr, bytes_after_ocr,
            "R3-M2 regression: subsequent OCR registration silently altered materialized bytes of already-saved revision!"
        );
    }

    #[test]
    fn test_codex_b1_m1_m2_insert_new_block_unrelated_page_and_ocr_dedup() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let page_rgb = RgbImage::from_pixel(600, 300, Rgb([246, 244, 239]));
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let im_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 600, "Height" => 300,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
            },
            page_rgb.as_raw().clone(),
        ));
        let res_id = doc.add_object(dictionary! { "XObject" => dictionary! { "Im0" => im_id } });
        let c_id = doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("q", vec![]),
                    Operation::new("cm", vec![300.into(), 0.into(), 0.into(), 150.into(), 0.into(), 0.into()]),
                    Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
                    Operation::new("Q", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let p0_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 300.into(), 150.into()],
            "Resources" => res_id, "Contents" => c_id,
        });
        let p1_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 300.into(), 150.into()],
            "Resources" => res_id, "Contents" => c_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![p0_id.into(), p1_id.into()], "Count" => 2 }),
        );
        let cat_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat_id);
        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();

        let make_scan_blk = |id: u64, page: u32, rect: RectPt, txt: &str| {
            let content = BlockContent::Text {
                spans: vec![RichSpan {
                    text: txt.into(),
                    font_family: "Arial".into(),
                    font_size_pt: 16.0,
                    color: ColorRgba::BLACK,
                    bold: false,
                    italic: false,
                }],
                line_height_factor: 1.2,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            };
            EditableBlock {
                id: BlockId(id),
                engine: BlockEngineKind::ScannedImage,
                capability: EditCapability::ScanEditable,
                source: SourceAnchor::ScanRegion {
                    page_index: page,
                    original_bounds: rect,
                    hidden_ocr_glyph_ids: vec![],
                    ocr_confidence: 0.99,
                },
                original_content: content.clone(),
                original_geometry: ParagraphGeometry::from_page_rect(rect),
                current: content,
                geometry: ParagraphGeometry::from_page_rect(rect),
                scan_params: ScanRepairParams::default(),
                synthesized_patch: None,
                z_order: id,
                dirty: false,
                version: 0,
            }
        };

        let r0 = RectPt::new(20.0, 20.0, 110.0, 46.0);
        let r_sibling = RectPt::new(20.0, 80.0, 110.0, 106.0);
        let r_p1 = RectPt::new(20.0, 20.0, 110.0, 46.0);
        let mut sess = DocumentSession::new(
            DocumentId(910),
            pdf_bytes,
            vec![
                make_scan_blk(1, 0, r0, "1111"),
                make_scan_blk(2, 0, r_sibling, "2222"),
                make_scan_blk(3, 1, r_p1, "PAGE2"),
            ],
        );

        // R1: Edit page 0 scan block with `prefer_same_page_glyphs = true` (freezes page 0 cutoff at ID 2).
        let _r1 = sess
            .commit_block_edit(
                BlockId(1),
                BlockContent::Text {
                    spans: vec![RichSpan {
                        text: "99".into(),
                        font_family: "Arial".into(),
                        font_size_pt: 16.0,
                        color: ColorRgba::BLACK,
                        bold: false,
                        italic: false,
                    }],
                    line_height_factor: 1.2,
                    alignment: TextAlignment::Left,
                    auto_shrink: false,
                },
                ParagraphGeometry::from_page_rect(r0),
                Some(ScanRepairParams {
                    prefer_same_page_glyphs: true,
                    scan_realism: 0.0,
                    ..Default::default()
                }),
            )
            .unwrap();

        // B1: Add an unrelated native text block (`insert_new_block`) -> R2 MUST inherit page 0's frozen cutoff!
        let (_, r2) = sess.insert_new_block(
            0,
            BlockEngineKind::NativeVector,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "Added Note".into(),
                    font_family: "Arial".into(),
                    font_size_pt: 12.0,
                    color: ColorRgba::BLACK,
                    bold: false,
                    italic: false,
                }],
                line_height_factor: 1.2,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            ParagraphGeometry::from_page_rect(RectPt::new(150.0, 20.0, 260.0, 42.0)),
        );
        sess.mark_saved(r2);
        let r2_bytes_before = materialize_revision(&sess, r2, &mut catalog, None).unwrap();

        // Now register a new OCR block containing "9999" on page 0 WITHOUT creating a revision
        let r_new_nine = RectPt::new(150.0, 80.0, 240.0, 106.0);
        let new_nine_id = sess.register_unedited_scan_region_block(make_scan_blk(0, 0, r_new_nine, "9999"));
        let eligible_r2: Vec<u64> = sess
            .atlas_source_blocks_at_revision(r2, 0)
            .into_iter()
            .map(|b| b.id.0)
            .collect();
        assert!(
            !eligible_r2.contains(&new_nine_id.0),
            "B1 regression: insert_new_block dropped page 0 frozen atlas cutoff (eligible={eligible_r2:?})"
        );
        let r2_bytes_after = materialize_revision(&sess, r2, &mut catalog, None).unwrap();
        assert_eq!(
            r2_bytes_before, r2_bytes_after,
            "B1 regression: saved R2 materialized bytes changed after later OCR discovery!"
        );

        // M1: Edit an unrelated block on page 1 -> R3 MUST still keep page 0's cutoff at ID 2 (NOT admit `new_nine_id`)!
        let r3 = sess
            .commit_block_edit(
                BlockId(3),
                BlockContent::Text {
                    spans: vec![RichSpan {
                        text: "PAGE2-EDITED".into(),
                        font_family: "Arial".into(),
                        font_size_pt: 16.0,
                        color: ColorRgba::BLACK,
                        bold: false,
                        italic: false,
                    }],
                    line_height_factor: 1.2,
                    alignment: TextAlignment::Left,
                    auto_shrink: false,
                },
                ParagraphGeometry::from_page_rect(r_p1),
                None,
            )
            .unwrap();
        let eligible_r3: Vec<u64> = sess
            .atlas_source_blocks_at_revision(r3, 0)
            .into_iter()
            .map(|b| b.id.0)
            .collect();
        assert!(
            !eligible_r3.contains(&new_nine_id.0),
            "M1 regression: editing page 1 silently refreshed page 0's frozen atlas cutoff (eligible={eligible_r3:?})"
        );

        // M2: Re-running `populate_detected_scan_blocks` with an overlapping clean frozen OCR block (`r_sibling`)
        // MUST NOT duplicate `BlockId(2)`!
        sess.populate_detected_scan_blocks(
            0,
            vec![make_scan_blk(999, 0, r_sibling, "2222")],
            None,
        );
        let overlapping_sibling_count = sess
            .blocks_on_page(0)
            .into_iter()
            .filter(|b| b.geometry.page_bounds().intersects(&r_sibling))
            .count();
        assert_eq!(
            overlapping_sibling_count, 1,
            "M2 regression: populate_detected_scan_blocks duplicated a clean frozen OCR block (count={overlapping_sibling_count})!"
        );
    }
}
