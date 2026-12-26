use std::io::Write;

use cosmic_text::{fontdb, CacheKey, CacheKeyFlags, SwashCache, SwashContent};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use image::{GenericImageView, Rgb, RgbImage, Rgba, RgbaImage};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Dictionary, Document, Object, Stream};

use crate::content::interpreter::{extract_page_box_spec, interpret_page};
use crate::content::rewrite::isolate_page_initial_graphics_state;
use crate::content::xobjects::{
    get_inherited_resources, get_page_content_stream_ids, resolve_dict, resolve_obj,
    resolve_page_object_id,
};
use crate::document::{BlockContent, EditableBlock, ScanRepairParams, SourceAnchor, SynthesizedScanPatch};
use crate::geometry::{PagePoint, PageViewportTransform, RectPt, ScreenPoint};
use crate::typography::{FontCatalog, ParagraphLayout};
use crate::{PdfCoreError, Result};

use super::glyph_atlas::PageGlyphAtlas;
use super::inpaint::inpaint_telea_patch;

#[derive(Debug, Clone, Copy)]
pub struct EffectiveScanResolution {
    pub dpi_x: f64,
    pub dpi_y: f64,
    pub chosen_dpi: u32,
}

impl EffectiveScanResolution {
    pub fn from_image_and_page(img_w: u32, img_h: u32, page_w_pt: f64, page_h_pt: f64) -> Self {
        let dpi_x = (img_w as f64 * 72.0 / page_w_pt.max(1.0)).clamp(72.0, 600.0);
        let dpi_y = (img_h as f64 * 72.0 / page_h_pt.max(1.0)).clamp(72.0, 600.0);
        let chosen = (0.5 * (dpi_x + dpi_y)).round() as u32;
        Self {
            dpi_x,
            dpi_y,
            chosen_dpi: chosen.clamp(96, 600),
        }
    }
}

pub const MAX_PARAGRAPH_TEXTURE_SIDE: u32 = 4096;
pub const MAX_PARAGRAPH_PIXELS: usize = 4 * 1024 * 1024; // 16 MiB RGBA max

#[derive(Debug, Clone)]
pub struct ParagraphRaster {
    pub image: RgbaImage,
    pub pixels_per_point: f64,
}

/// Computes a safe paragraph rasterization DPI guaranteed to keep both axes `<= max_side`
/// and total RGBA pixels `<= MAX_PARAGRAPH_PIXELS` without an artificial minimum-scale floor (fixes B4 & R2-M5).
pub fn clamp_paragraph_raster_dpi(layout: &ParagraphLayout, desired_dpi: f64, max_side: u32) -> f64 {
    let clamped_side = max_side.clamp(1, MAX_PARAGRAPH_TEXTURE_SIDE);
    let side_cap = if clamped_side > 16 {
        (clamped_side - 8) as f64
    } else {
        clamped_side as f64
    };
    let req_w = layout
        .lines
        .iter()
        .map(|l| l.width_pt)
        .fold(layout.bounds_local.width(), f64::max)
        .max(1.0);
    let req_h = layout
        .overflow
        .map(|o| o.required_height_pt)
        .unwrap_or_else(|| layout.bounds_local.height())
        .max(layout.bounds_local.height())
        .max(1.0);
    let max_scale_w = side_cap / req_w;
    let max_scale_h = side_cap / req_h;
    let max_scale_area =
        ((MAX_PARAGRAPH_PIXELS as f64 * 0.96) / ((req_w + 12.0) * (req_h + 12.0))).sqrt();
    let desired_scale = (desired_dpi / 72.0).max(1e-4);
    let safe_scale = desired_scale
        .min(max_scale_w)
        .min(max_scale_h)
        .min(max_scale_area)
        .max(1e-6);
    safe_scale * 72.0
}

pub fn rasterize_layout_to_rgba(
    catalog: &mut FontCatalog,
    layout: &ParagraphLayout,
    dpi: f64,
    scan_realism: f32,
    grain_seed: u64,
) -> RgbaImage {
    rasterize_layout_with_scale(
        catalog,
        layout,
        dpi,
        scan_realism,
        grain_seed,
        MAX_PARAGRAPH_TEXTURE_SIDE,
    )
    .image
}

pub fn rasterize_layout_with_scale(
    catalog: &mut FontCatalog,
    layout: &ParagraphLayout,
    dpi: f64,
    scan_realism: f32,
    grain_seed: u64,
    max_side: u32,
) -> ParagraphRaster {
    let params = ScanRepairParams {
        scan_realism,
        grain_seed,
        ..Default::default()
    };
    rasterize_layout_with_optics(catalog, layout, dpi, &params, max_side, None)
}

pub fn rasterize_layout_with_optics(
    catalog: &mut FontCatalog,
    layout: &ParagraphLayout,
    dpi: f64,
    params: &ScanRepairParams,
    max_side: u32,
    atlas: Option<&PageGlyphAtlas>,
) -> ParagraphRaster {
    let side_limit = max_side.clamp(1, MAX_PARAGRAPH_TEXTURE_SIDE);
    let pad = if side_limit > 16 { 8 } else { 0 };
    let safe_dpi = clamp_paragraph_raster_dpi(layout, dpi, side_limit);
    let mut scale = (safe_dpi / 72.0).max(1e-6);
    let h_factor = (params.horiz_scale_pct / 100.0).clamp(0.75, 1.30) as f64;
    let pos_h_factor = h_factor / layout.horiz_scale_applied.clamp(0.75, 1.30);
    let box_w = layout.bounds_local.width().max(1.0);
    let line_anchors: Vec<f64> = layout
        .lines
        .iter()
        .enumerate()
        .map(|(li, l)| {
            let min_x = layout
                .glyphs
                .iter()
                .filter(|g| g.line_index == li)
                .map(|g| g.x_pt)
                .fold(f64::INFINITY, f64::min);
            if !min_x.is_finite() || min_x <= 0.75 {
                0.0
            } else if (box_w - (min_x + l.width_pt)).abs() <= 1.25 {
                box_w
            } else {
                0.5 * box_w
            }
        })
        .collect();

    let req_w = layout
        .lines
        .iter()
        .map(|l| l.width_pt * pos_h_factor.max(1.0))
        .fold(layout.bounds_local.width(), f64::max)
        .max(1.0);
    let req_h = layout
        .overflow
        .map(|o| o.required_height_pt)
        .unwrap_or_else(|| layout.bounds_local.height())
        .max(layout.bounds_local.height())
        .max(1.0);
    let mut px_w = ((req_w * scale).ceil() as u32)
        .saturating_add(pad)
        .clamp(1, side_limit);
    let mut px_h = ((req_h * scale).ceil() as u32)
        .saturating_add(pad)
        .clamp(1, side_limit);
    // R2-M5: Enforce absolute integer pixel-product budget even on 300,000 x 300,000 pt geometries!
    if (px_w as usize).saturating_mul(px_h as usize) > MAX_PARAGRAPH_PIXELS {
        let shrink = (MAX_PARAGRAPH_PIXELS as f64 / ((px_w as f64) * (px_h as f64))).sqrt();
        px_w = ((px_w as f64 * shrink).floor() as u32).clamp(1, side_limit);
        px_h = ((px_h as f64 * shrink).floor() as u32).clamp(1, side_limit);
        scale = (scale * shrink).max(1e-6);
    }
    let buf_len = (px_w as usize).saturating_mul(px_h as usize);

    let mut r_buf = vec![0.0f32; buf_len];
    let mut g_buf = vec![0.0f32; buf_len];
    let mut b_buf = vec![0.0f32; buf_len];
    let mut a_buf = vec![0.0f32; buf_len];

    let mut swash = SwashCache::new();

    for glyph in &layout.glyphs {
        let anchor_x = line_anchors.get(glyph.line_index).copied().unwrap_or(0.0);
        let eff_glyph_x_pt =
            (anchor_x + (glyph.x_pt - anchor_x) * pos_h_factor + glyph.x_offset_pt * pos_h_factor)
                .max(0.0);

        // Tier 1C: Same-page authentic scanned character reuse (`真字拼贴`) when enabled & matched!
        if params.prefer_same_page_glyphs && glyph.is_cluster_start && glyph.cluster_glyph_count == 1
        {
            let mut ch_iter = glyph.unicode_cluster.chars();
            if let (Some(ch), None) = (ch_iter.next(), ch_iter.next()) {
                if let Some(tpl) = atlas.and_then(|at| at.get(ch)) {
                    let nom_h_px = (glyph.font_size_pt * 0.84 * scale).max(2.0);
                    let dst_h = (nom_h_px * tpl.rel_height as f64).round().max(1.0) as i32;
                    let tpl_aspect =
                        tpl.rgba.width() as f64 / (tpl.rgba.height().max(1) as f64);
                    let dst_w = (dst_h as f64 * tpl_aspect * h_factor).round().max(1.0) as i32;
                    let base_y =
                        ((glyph.baseline_y_pt - glyph.y_offset_pt) * scale).round() as i32;
                    let bot_y =
                        base_y - (nom_h_px * tpl.rel_bottom_lift as f64).round() as i32;
                    let top_y = bot_y - dst_h;
                    let left_x = (eff_glyph_x_pt * scale).round() as i32;

                    for row in 0..dst_h {
                        let py = top_y + row;
                        if py < 0 || py >= px_h as i32 {
                            continue;
                        }
                        let sv = ((row as f64 + 0.5) / dst_h as f64) * tpl.rgba.height() as f64
                            - 0.5;
                        for col in 0..dst_w {
                            let px = left_x + col;
                            if px < 0 || px >= px_w as i32 {
                                continue;
                            }
                            let su = ((col as f64 + 0.5) / dst_w as f64)
                                * tpl.rgba.width() as f64
                                - 0.5;
                            let (pr, pg, pb, a) = sample_bilinear_premul_rgba(&tpl.rgba, su, sv);
                            if a <= 0.004 {
                                continue;
                            }
                            let dst_idx = (py as u32 * px_w + px as u32) as usize;
                            if a > a_buf[dst_idx] {
                                a_buf[dst_idx] = a;
                                r_buf[dst_idx] = (pr / a).clamp(0.0, 255.0);
                                g_buf[dst_idx] = (pg / a).clamp(0.0, 255.0);
                                b_buf[dst_idx] = (pb / a).clamp(0.0, 255.0);
                            }
                        }
                    }
                    continue;
                }
            }
        }

        let Some(entry) = catalog.face(&glyph.face_key) else {
            continue;
        };
        let fontdb_id = entry.fontdb_id;
        let weight = if glyph.synthetic_bold || entry.bold {
            fontdb::Weight::BOLD
        } else {
            fontdb::Weight::NORMAL
        };
        let mut flags = CacheKeyFlags::empty();
        if glyph.synthetic_italic {
            flags |= CacheKeyFlags::FAKE_ITALIC;
        }

        let gx = (eff_glyph_x_pt * scale) as f32;
        let gy = ((glyph.baseline_y_pt - glyph.y_offset_pt) * scale) as f32;
        let (ckey, bin_x, bin_y) = CacheKey::new(
            fontdb_id,
            glyph.original_gid,
            (glyph.font_size_pt * scale) as f32,
            (gx, gy),
            weight,
            flags,
        );

        let Some(swash_img) = swash.get_image_uncached(&mut catalog.font_system, ckey) else {
            continue;
        };

        let left = bin_x + (swash_img.placement.left as f64 * h_factor).round() as i32;
        let top = bin_y - swash_img.placement.top;
        let src_gw = swash_img.placement.width as i32;
        let dst_gw = ((src_gw as f64 * h_factor).round() as i32).max(1);
        let gh = swash_img.placement.height as i32;

        for row in 0..gh {
            let py = top + row;
            if py < 0 || py >= px_h as i32 {
                continue;
            }
            for col in 0..dst_gw {
                let px = left + col;
                if px < 0 || px >= px_w as i32 {
                    continue;
                }
                let src_col = if dst_gw == src_gw {
                    col
                } else {
                    (((col as f64 + 0.5) / dst_gw as f64) * src_gw as f64)
                        .floor()
                        .clamp(0.0, (src_gw - 1).max(0) as f64) as i32
                };
                let src_idx = (row * src_gw + src_col) as usize;
                let alpha = match swash_img.content {
                    SwashContent::Mask => {
                        swash_img.data.get(src_idx).copied().unwrap_or(0) as f32 / 255.0
                    }
                    SwashContent::Color => {
                        swash_img.data.get(src_idx * 4 + 3).copied().unwrap_or(0) as f32 / 255.0
                    }
                    SwashContent::SubpixelMask => {
                        let r = swash_img.data.get(src_idx * 3).copied().unwrap_or(0) as f32;
                        let g = swash_img.data.get(src_idx * 3 + 1).copied().unwrap_or(0) as f32;
                        let b = swash_img.data.get(src_idx * 3 + 2).copied().unwrap_or(0) as f32;
                        (r + g + b) / (3.0 * 255.0)
                    }
                };
                if alpha <= 0.002 {
                    continue;
                }
                let dst_idx = (py as u32 * px_w + px as u32) as usize;
                if alpha > a_buf[dst_idx] {
                    a_buf[dst_idx] = alpha;
                    r_buf[dst_idx] = glyph.color.r as f32;
                    g_buf[dst_idx] = glyph.color.g as f32;
                    b_buf[dst_idx] = glyph.color.b as f32;
                }
            }
        }
    }

    // Apply continuous `stroke_weight_delta` morphological alpha thickening/thinning (mimics copier ink spread)
    let weight_delta = params.stroke_weight_delta.clamp(-0.60, 1.0);
    if weight_delta.abs() > 0.03 && px_w >= 3 && px_h >= 3 {
        let prev_a = a_buf.clone();
        let prev_r = r_buf.clone();
        let prev_g = g_buf.clone();
        let prev_b = b_buf.clone();
        let stride = px_w as usize;
        for y in 1..(px_h as usize - 1) {
            for x in 1..(stride - 1) {
                let idx = y * stride + x;
                let nbrs = [idx - 1, idx + 1, idx - stride, idx + stride];
                if weight_delta > 0.0 {
                    let mut best_n = idx;
                    let mut max_na = prev_a[idx];
                    for &n in &nbrs {
                        if prev_a[n] > max_na {
                            max_na = prev_a[n];
                            best_n = n;
                        }
                    }
                    if max_na > prev_a[idx] {
                        a_buf[idx] =
                            (prev_a[idx] + weight_delta * (max_na - prev_a[idx])).clamp(0.0, 1.0);
                        if prev_a[idx] <= 0.02 {
                            r_buf[idx] = prev_r[best_n];
                            g_buf[idx] = prev_g[best_n];
                            b_buf[idx] = prev_b[best_n];
                        }
                    }
                } else {
                    let min_na = nbrs
                        .iter()
                        .map(|&n| prev_a[n])
                        .fold(prev_a[idx], f32::min);
                    a_buf[idx] =
                        (prev_a[idx] + weight_delta * (prev_a[idx] - min_na)).clamp(0.0, 1.0);
                }
            }
        }
    }

    // Apply scan realism: subtle scanner optical 3x3 MTF blur + deterministic ink mottling
    let realism = params.scan_realism.clamp(0.0, 1.0);
    let grain_seed = params.grain_seed;
    if realism > 0.05 && px_w >= 3 && px_h >= 3 {
        let orig_a = a_buf.clone();
        let center_w = 1.0 - 0.36 * realism;
        let side_w = (0.36 * realism) / 4.0;
        let mut rng = grain_seed ^ 0x517C_C1B7_2722_0A95;

        for y in 1..(px_h - 1) {
            for x in 1..(px_w - 1) {
                let idx = (y * px_w + x) as usize;
                let blurred = orig_a[idx] * center_w
                    + (orig_a[idx - 1]
                        + orig_a[idx + 1]
                        + orig_a[idx - px_w as usize]
                        + orig_a[idx + px_w as usize])
                        * side_w;
                if blurred > 0.01 {
                    rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let jitter = (((rng >> 40) as i32 % 21) - 10) as f32 * 0.005 * realism;
                    a_buf[idx] = (blurred * (1.0 + 0.06 * realism + jitter)).clamp(0.0, 1.0);
                    if r_buf[idx] == 0.0 && g_buf[idx] == 0.0 && b_buf[idx] == 0.0 {
                        // Inherit nearest non-zero ink color on feathered edge
                        for n in [idx - 1, idx + 1, idx - px_w as usize, idx + px_w as usize] {
                            if orig_a[n] > 0.05 {
                                r_buf[idx] = r_buf[n];
                                g_buf[idx] = g_buf[n];
                                b_buf[idx] = b_buf[n];
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    let mut out = RgbaImage::new(px_w, px_h);
    for y in 0..px_h {
        for x in 0..px_w {
            let idx = (y * px_w + x) as usize;
            let a = (a_buf[idx] * 255.0).round().clamp(0.0, 255.0) as u8;
            out.put_pixel(
                x,
                y,
                Rgba([
                    r_buf[idx].round().clamp(0.0, 255.0) as u8,
                    g_buf[idx].round().clamp(0.0, 255.0) as u8,
                    b_buf[idx].round().clamp(0.0, 255.0) as u8,
                    a,
                ]),
            );
        }
    }
    ParagraphRaster {
        image: out,
        pixels_per_point: scale,
    }
}

fn sample_bilinear_premul_rgba(img: &RgbaImage, u: f64, v: f64) -> (f32, f32, f32, f32) {
    let (w, h) = (img.width() as i32, img.height() as i32);
    if u < -0.5 || v < -0.5 || u >= w as f64 - 0.5 || v >= h as f64 - 0.5 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let x0 = u.floor() as i32;
    let y0 = v.floor() as i32;
    let fx = (u - x0 as f64) as f32;
    let fy = (v - y0 as f64) as f32;

    let fetch = |x: i32, y: i32| -> (f32, f32, f32, f32) {
        if x < 0 || y < 0 || x >= w || y >= h {
            (0.0, 0.0, 0.0, 0.0)
        } else {
            let p = img.get_pixel(x as u32, y as u32).0;
            let a = p[3] as f32 / 255.0;
            (p[0] as f32 * a, p[1] as f32 * a, p[2] as f32 * a, a)
        }
    };

    let c00 = fetch(x0, y0);
    let c10 = fetch(x0 + 1, y0);
    let c01 = fetch(x0, y0 + 1);
    let c11 = fetch(x0 + 1, y0 + 1);

    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;

    (
        c00.0 * w00 + c10.0 * w10 + c01.0 * w01 + c11.0 * w11,
        c00.1 * w00 + c10.1 * w10 + c01.1 * w01 + c11.1 * w11,
        c00.2 * w00 + c10.2 * w10 + c01.2 * w01 + c11.2 * w11,
        (c00.3 * w00 + c10.3 * w10 + c01.3 * w01 + c11.3 * w11).clamp(0.0, 1.0),
    )
}

/// Returns an `RgbaImage` for `patch`, applying smooth 4-pixel edge alpha feathering when the
/// patch is fully opaque so live `ParagraphEditor` preview and PDF export match pixel-for-pixel (fixes M4).
pub fn feather_synthesized_patch_rgba(patch: &SynthesizedScanPatch) -> Option<RgbaImage> {
    if patch.width == 0
        || patch.height == 0
        || patch.rgba_pixels.len() < (patch.width as usize).saturating_mul(patch.height as usize).saturating_mul(4)
    {
        return None;
    }
    let byte_len = (patch.width as usize) * (patch.height as usize) * 4;
    let mut img = RgbaImage::from_raw(patch.width, patch.height, patch.rgba_pixels[..byte_len].to_vec())?;
    let is_fully_opaque = img.pixels().all(|p| p.0[3] >= 250);
    if is_fully_opaque && patch.width >= 4 && patch.height >= 4 {
        let feather = 4.0f32
            .min(patch.width as f32 * 0.25)
            .min(patch.height as f32 * 0.25)
            .max(1.0);
        let w = patch.width;
        let h = patch.height;
        for y in 0..h {
            let dy = (y as f32 + 0.5).min(h as f32 - (y as f32 + 0.5));
            let wy = (dy / feather).clamp(0.0, 1.0);
            for x in 0..w {
                let dx = (x as f32 + 0.5).min(w as f32 - (x as f32 + 0.5));
                let wx = (dx / feather).clamp(0.0, 1.0);
                let factor = wx * wy;
                if factor < 0.999 {
                    let p = img.get_pixel_mut(x, y);
                    p.0[3] = (p.0[3] as f32 * factor).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
    Some(img)
}

fn blend_synthesized_patch_onto_rgb(
    working: &mut RgbImage,
    patch: &SynthesizedScanPatch,
    dst_rect_pt: RectPt,
    sx: f64,
    sy: f64,
) {
    let Some(patch_img) = feather_synthesized_patch_rgba(patch) else {
        return;
    };
    let (iw, ih) = (working.width(), working.height());
    let ox_f = dst_rect_pt.x0 * sx;
    let oy_f = dst_rect_pt.y0 * sy;
    let dw_f = (dst_rect_pt.width() * sx).max(1.0);
    let dh_f = (dst_rect_pt.height() * sy).max(1.0);

    let dst_x0 = ox_f.floor().max(0.0) as u32;
    let dst_y0 = oy_f.floor().max(0.0) as u32;
    let dst_x1 = ((ox_f + dw_f).ceil().max(0.0) as u32).min(iw);
    let dst_y1 = ((oy_f + dh_f).ceil().max(0.0) as u32).min(ih);

    for py in dst_y0..dst_y1 {
        let ny = (py as f64 + 0.5 - oy_f) / dh_f;
        let sv = ny * patch.height as f64 - 0.5;
        for px in dst_x0..dst_x1 {
            let nx = (px as f64 + 0.5 - ox_f) / dw_f;
            let su = nx * patch.width as f64 - 0.5;
            let (pr, pg, pb, raw_a) = sample_bilinear_premul_rgba(&patch_img, su, sv);
            let a = raw_a.clamp(0.0, 1.0);
            if a > 0.003 {
                let dp = working.get_pixel(px, py).0;
                let r = (dp[0] as f32 * (1.0 - a) + pr).round().clamp(0.0, 255.0) as u8;
                let g = (dp[1] as f32 * (1.0 - a) + pg).round().clamp(0.0, 255.0) as u8;
                let b = (dp[2] as f32 * (1.0 - a) + pb).round().clamp(0.0, 255.0) as u8;
                working.put_pixel(px, py, Rgb([r, g, b]));
            }
        }
    }
}

pub fn render_scan_edits_preview_from_source(
    source_page_rgb: &RgbImage,
    page_width_pt: f64,
    page_height_pt: f64,
    blocks_in_z_order: &[(&EditableBlock, Option<&ParagraphLayout>)],
    catalog: &mut FontCatalog,
) -> RgbImage {
    let local_blocks: Vec<&EditableBlock> = blocks_in_z_order.iter().map(|(b, _)| *b).collect();
    render_scan_edits_preview_with_atlas_blocks(
        source_page_rgb,
        page_width_pt,
        page_height_pt,
        blocks_in_z_order,
        &local_blocks,
        catalog,
    )
}

pub fn render_scan_edits_preview_with_atlas_blocks(
    source_page_rgb: &RgbImage,
    page_width_pt: f64,
    page_height_pt: f64,
    blocks_in_z_order: &[(&EditableBlock, Option<&ParagraphLayout>)],
    atlas_source_blocks: &[&EditableBlock],
    catalog: &mut FontCatalog,
) -> RgbImage {
    render_scan_edits_preview_with_optional_atlas(
        source_page_rgb,
        page_width_pt,
        page_height_pt,
        blocks_in_z_order,
        atlas_source_blocks,
        None,
        catalog,
    )
}

pub fn render_scan_edits_preview_with_optional_atlas(
    source_page_rgb: &RgbImage,
    page_width_pt: f64,
    page_height_pt: f64,
    blocks_in_z_order: &[(&EditableBlock, Option<&ParagraphLayout>)],
    atlas_source_blocks: &[&EditableBlock],
    precomputed_atlas: Option<&PageGlyphAtlas>,
    catalog: &mut FontCatalog,
) -> RgbImage {
    let mut working = source_page_rgb.clone();
    if blocks_in_z_order.is_empty() {
        return working;
    }

    let (iw, ih) = (source_page_rgb.width(), source_page_rgb.height());
    if iw == 0 || ih == 0 {
        return working;
    }
    let page_domain = RectPt::new(0.0, 0.0, page_width_pt.max(1.0), page_height_pt.max(1.0));
    let sx = iw as f64 / page_width_pt.max(1.0);
    let sy = ih as f64 / page_height_pt.max(1.0);
    let res = EffectiveScanResolution::from_image_and_page(iw, ih, page_width_pt, page_height_pt);
    let eff_dpi = 0.5 * (res.dpi_x + res.dpi_y);

    // Pass 1: Repair every edited block's original source region directly from `source_page_rgb`
    // (guarantees zero cumulative degradation and never wipes out overlapping foreground text!)
    for (blk, _) in blocks_in_z_order {
        let orig_rect = match &blk.source {
            SourceAnchor::ScanRegion {
                original_bounds, ..
            }
            | SourceAnchor::NativeGlyphs {
                original_bounds, ..
            } => Some(*original_bounds),
            SourceAnchor::Inserted { .. } => None,
        };
        let Some(raw_ob) = orig_rect else {
            continue;
        };
        let Some(ob) = raw_ob.intersection(&page_domain) else {
            continue;
        };

        let pad_px = (blk.scan_params.mask_dilation_px as u32 + 12).max(12);
        let ex0 = ((ob.x0 * sx).floor().max(0.0) as u32).min(iw - 1);
        let ey0 = ((ob.y0 * sy).floor().max(0.0) as u32).min(ih - 1);
        let ex1 = ((ob.x1 * sx).ceil().max((ex0 + 1) as f64) as u32).min(iw);
        let ey1 = ((ob.y1 * sy).ceil().max((ey0 + 1) as f64) as u32).min(ih);
        if ex1 <= ex0 || ey1 <= ey0 {
            continue;
        }

        let cx0 = ex0.saturating_sub(pad_px);
        let cy0 = ey0.saturating_sub(pad_px);
        let cx1 = (ex1 + pad_px).min(iw);
        let cy1 = (ey1 + pad_px).min(ih);

        let sub_patch = source_page_rgb
            .view(cx0, cy0, cx1 - cx0, cy1 - cy0)
            .to_image();
        let inner = (ex0 - cx0, ey0 - cy0, ex1 - cx0, ey1 - cy0);
        let repaired = inpaint_telea_patch(
            &sub_patch,
            inner,
            blk.scan_params.mask_dilation_px,
            blk.scan_params.protect_lines,
            blk.scan_params.grain_seed ^ blk.id.0,
        );

        // Copy strictly the inner repaired region onto `working`
        for y in inner.1..inner.3 {
            for x in inner.0..inner.2 {
                working.put_pixel(cx0 + x, cy0 + y, *repaired.clean_rgb.get_pixel(x, y));
            }
        }
    }

    // Pass 2: Composite replacement glyphs (or AI-synthesized patches / same-page authentic characters) in deterministic ascending z_order
    let any_wants_atlas = blocks_in_z_order
        .iter()
        .any(|(b, _)| b.scan_params.prefer_same_page_glyphs && b.active_synthesized_patch().is_none());
    let owned_atlas = if any_wants_atlas && precomputed_atlas.is_none() {
        Some(PageGlyphAtlas::extract_from_page(
            source_page_rgb,
            page_width_pt,
            page_height_pt,
            atlas_source_blocks,
        ))
    } else {
        None
    };
    let page_atlas_ref = if any_wants_atlas {
        precomputed_atlas.or(owned_atlas.as_ref())
    } else {
        None
    };

    let mut sorted: Vec<(&EditableBlock, Option<&ParagraphLayout>)> = blocks_in_z_order.to_vec();
    sorted.sort_by_key(|(b, _)| b.z_order);

    for (blk, layout_opt) in sorted {
        if blk.current == BlockContent::Deleted {
            continue;
        }
        if let Some(ai_patch) = blk.active_synthesized_patch() {
            let dst_rect = blk.geometry.page_bounds();
            if dst_rect.intersection(&page_domain).is_some() {
                blend_synthesized_patch_onto_rgb(&mut working, ai_patch, dst_rect, sx, sy);
            }
            continue;
        }
        let Some(layout) = layout_opt else {
            continue;
        };
        let mut eff_params = blk.scan_params;
        eff_params.grain_seed ^= blk.id.0;
        let raster = rasterize_layout_with_optics(
            catalog,
            layout,
            eff_dpi,
            &eff_params,
            MAX_PARAGRAPH_TEXTURE_SIDE,
            page_atlas_ref,
        );
        let rgba = &raster.image;
        let src_scale = raster.pixels_per_point.max(1e-6);
        let page_rect = painted_scan_block_page_bounds(blk, Some(layout));
        if page_rect.intersection(&page_domain).is_none() {
            continue;
        }

        // R2-B1: Preserve exact physical glyph coordinates in page points even when `src_scale`
        // was reduced by the paragraph pixel budget or when scan DPI is anisotropic (`sx != sy`)!
        if (src_scale - sx).abs() <= 1e-3 && (src_scale - sy).abs() <= 1e-3 {
            let ox_i = (page_rect.x0 * sx).round() as i64;
            let oy_i = (page_rect.y0 * sy).round() as i64;
            for y in 0..rgba.height() {
                let py_i = oy_i + y as i64;
                if py_i < 0 {
                    continue;
                }
                let py = py_i as u32;
                if py >= ih {
                    break;
                }
                for x in 0..rgba.width() {
                    let px_i = ox_i + x as i64;
                    if px_i < 0 {
                        continue;
                    }
                    let px = px_i as u32;
                    if px >= iw {
                        break;
                    }
                    let sp = rgba.get_pixel(x, y).0;
                    let a = sp[3] as f32 / 255.0;
                    if a > 0.003 {
                        let dp = working.get_pixel(px, py).0;
                        let r = (dp[0] as f32 * (1.0 - a) + sp[0] as f32 * a).round() as u8;
                        let g = (dp[1] as f32 * (1.0 - a) + sp[1] as f32 * a).round() as u8;
                        let b = (dp[2] as f32 * (1.0 - a) + sp[2] as f32 * a).round() as u8;
                        working.put_pixel(px, py, Rgb([r, g, b]));
                    }
                }
            }
        } else {
            let ox_f = page_rect.x0 * sx;
            let oy_f = page_rect.y0 * sy;
            let dst_w_px = (rgba.width() as f64 / src_scale) * sx;
            let dst_h_px = (rgba.height() as f64 / src_scale) * sy;
            let dst_x0 = ox_f.floor().max(0.0) as u32;
            let dst_y0 = oy_f.floor().max(0.0) as u32;
            let dst_x1 = ((ox_f + dst_w_px).ceil().max(0.0) as u32).min(iw);
            let dst_y1 = ((oy_f + dst_h_px).ceil().max(0.0) as u32).min(ih);

            for py in dst_y0..dst_y1 {
                let ly_pt = (py as f64 + 0.5 - oy_f) / sy;
                let sv = ly_pt * src_scale - 0.5;
                for px in dst_x0..dst_x1 {
                    let lx_pt = (px as f64 + 0.5 - ox_f) / sx;
                    let su = lx_pt * src_scale - 0.5;
                    let (pr, pg, pb, a) = sample_bilinear_premul_rgba(rgba, su, sv);
                    if a > 0.003 {
                        let dp = working.get_pixel(px, py).0;
                        let r = (dp[0] as f32 * (1.0 - a) + pr).round().clamp(0.0, 255.0) as u8;
                        let g = (dp[1] as f32 * (1.0 - a) + pg).round().clamp(0.0, 255.0) as u8;
                        let b = (dp[2] as f32 * (1.0 - a) + pb).round().clamp(0.0, 255.0) as u8;
                        working.put_pixel(px, py, Rgb([r, g, b]));
                    }
                }
            }
        }
    }

    working
}

/// Authoritative page-space painted bounds of a scan block including any multiline overflow (fixes B2).
fn painted_scan_block_page_bounds(
    blk: &EditableBlock,
    layout_opt: Option<&ParagraphLayout>,
) -> RectPt {
    let base = blk.geometry.page_bounds();
    let Some(lay) = layout_opt else {
        return base;
    };
    let h_factor = (blk.scan_params.horiz_scale_pct / 100.0).clamp(0.75, 1.30) as f64;
    let pos_h_factor = (h_factor / lay.horiz_scale_applied.clamp(0.75, 1.30)).max(1.0);
    let req_w = lay
        .lines
        .iter()
        .map(|l| l.width_pt * pos_h_factor)
        .fold(lay.bounds_local.width(), f64::max);
    let req_h = lay
        .overflow
        .map(|o| o.required_height_pt)
        .unwrap_or_else(|| lay.bounds_local.height())
        .max(lay.bounds_local.height());
    let orig = blk.geometry.local_bounds;
    let (p0x, p0y) = blk.geometry.local_to_page.apply(orig.x0, orig.y0);
    let (p1x, p1y) = blk
        .geometry
        .local_to_page
        .apply(orig.x0 + req_w, orig.y0 + req_h);
    base.union(&RectPt::new(p0x, p0y, p1x, p1y))
}

/// Selects `/DeviceRGB` whenever any pixel in `sub` has adjacent-channel difference `> 2`
/// (`|R-G| > 2 || |G-B| > 2`) or overlaps a non-gray image XObject; uses `/DeviceGray` only for
/// strictly neutral patches overlapping `/DeviceGray` scan images (fixes R2-M8 & R3-N2).
fn select_patch_colorspace(
    doc: &Document,
    page_index: u32,
    cluster_pt: &RectPt,
    sub: &RgbImage,
) -> &'static str {
    let has_chromatic = sub
        .pixels()
        .any(|p| p.0[0].abs_diff(p.0[1]) > 2 || p.0[1].abs_diff(p.0[2]) > 2);
    if has_chromatic {
        return "DeviceRGB";
    }
    if let Ok(ip) = interpret_page(doc, page_index) {
        let mut saw_overlapping_gray = false;
        for im in &ip.images {
            if im.page_bounds.intersects(cluster_pt) {
                if let Ok(Object::Stream(s)) = doc.get_object(im.xobject_id) {
                    let cs = s
                        .dict
                        .get(b"ColorSpace")
                        .ok()
                        .and_then(|o| resolve_obj(doc, o).as_name().ok());
                    if cs == Some(b"DeviceGray") {
                        saw_overlapping_gray = true;
                    } else {
                        return "DeviceRGB";
                    }
                }
            }
        }
        if saw_overlapping_gray {
            return "DeviceGray";
        }
    }
    "DeviceRGB"
}

pub fn composite_scan_edits_onto_page(
    doc: &mut Document,
    page_index: u32,
    source_page_rgb: &RgbImage,
    blocks_in_z_order: &[(&EditableBlock, Option<&ParagraphLayout>)],
    catalog: &mut FontCatalog,
) -> Result<()> {
    let local_blocks: Vec<&EditableBlock> = blocks_in_z_order.iter().map(|(b, _)| *b).collect();
    composite_scan_edits_onto_page_with_atlas(
        doc,
        page_index,
        source_page_rgb,
        blocks_in_z_order,
        &local_blocks,
        catalog,
    )
}

pub fn composite_scan_edits_onto_page_with_atlas(
    doc: &mut Document,
    page_index: u32,
    source_page_rgb: &RgbImage,
    blocks_in_z_order: &[(&EditableBlock, Option<&ParagraphLayout>)],
    atlas_source_blocks: &[&EditableBlock],
    catalog: &mut FontCatalog,
) -> Result<()> {
    composite_scan_edits_onto_page_with_precomputed_atlas(
        doc,
        page_index,
        source_page_rgb,
        blocks_in_z_order,
        atlas_source_blocks,
        None,
        catalog,
    )
}

pub fn composite_scan_edits_onto_page_with_precomputed_atlas(
    doc: &mut Document,
    page_index: u32,
    source_page_rgb: &RgbImage,
    blocks_in_z_order: &[(&EditableBlock, Option<&ParagraphLayout>)],
    atlas_source_blocks: &[&EditableBlock],
    precomputed_atlas: Option<&PageGlyphAtlas>,
    catalog: &mut FontCatalog,
) -> Result<()> {
    if blocks_in_z_order.is_empty() {
        return Ok(());
    }
    // R3-B2: Reject scan compositing if any replacement layout has unresolved missing characters
    // UNLESS an active AI-synthesized patch covers that block!
    for (blk, lay_opt) in blocks_in_z_order {
        if blk.current != BlockContent::Deleted && blk.active_synthesized_patch().is_none() {
            if let Some(lay) = lay_opt {
                if !lay.missing_characters.is_empty() {
                    return Err(PdfCoreError::FontUnavailable(format!(
                        "扫描替换文本包含当前可用字体缺失的字符：{:?}",
                        lay.missing_characters
                    )));
                }
            }
        }
    }

    let page_id = resolve_page_object_id(doc, page_index)?;
    let box_spec = extract_page_box_spec(doc, page_id);
    let viewport = PageViewportTransform {
        spec: box_spec,
        page_origin_screen: ScreenPoint::new(0.0, 0.0),
        zoom: 1.0,
        pixels_per_point: 1.0,
    };
    let (page_w_pt, page_h_pt) = viewport.page_dimensions_pt();

    // 1. Render composite from source raster at source-aware resolution
    let composited = render_scan_edits_preview_with_optional_atlas(
        source_page_rgb,
        page_w_pt,
        page_h_pt,
        blocks_in_z_order,
        atlas_source_blocks,
        precomputed_atlas,
        catalog,
    );

    // 2. Partition edited scan blocks into tight, non-origin-polluted connected patch rectangles
    // using authoritative painted overflow bounds so overflowing lines are NEVER cropped (fixes B5, R2-M7 & B2!)
    let page_domain = RectPt::new(0.0, 0.0, page_w_pt.max(1.0), page_h_pt.max(1.0));
    let mut patch_clusters: Vec<RectPt> = Vec::new();
    for (blk, lay_opt) in blocks_in_z_order {
        let mut r = painted_scan_block_page_bounds(blk, *lay_opt);
        if let SourceAnchor::ScanRegion {
            original_bounds, ..
        }
        | SourceAnchor::NativeGlyphs {
            original_bounds, ..
        } = &blk.source
        {
            r = r.union(original_bounds);
        }
        let Some(clipped) = r.expand(4.0).intersection(&page_domain) else {
            continue;
        };
        if let Some(existing) = patch_clusters.iter_mut().find(|c| c.intersects(&clipped)) {
            *existing = existing.union(&clipped);
        } else {
            patch_clusters.push(clipped);
        }
    }

    if patch_clusters.is_empty() {
        return Ok(());
    }

    let (iw, ih) = (composited.width(), composited.height());
    if iw == 0 || ih == 0 {
        return Ok(());
    }
    let sx = iw as f64 / page_w_pt.max(1.0);
    let sy = ih as f64 / page_h_pt.max(1.0);

    let mut res = get_inherited_resources(doc, page_id);
    let mut xdict: Dictionary = res
        .get(b"XObject")
        .ok()
        .and_then(|o| resolve_dict(doc, o).cloned())
        .unwrap_or_default();
    let mut overlay_ops = Vec::new();

    for cluster_pt in patch_clusters {
        let ix0 = ((cluster_pt.x0 * sx).floor().max(0.0) as u32).min(iw - 1);
        let iy0 = ((cluster_pt.y0 * sy).floor().max(0.0) as u32).min(ih - 1);
        let ix1 = ((cluster_pt.x1 * sx).ceil().max((ix0 + 1) as f64) as u32).min(iw);
        let iy1 = ((cluster_pt.y1 * sy).ceil().max((iy0 + 1) as f64) as u32).min(ih);
        if ix1 <= ix0 || iy1 <= iy0 {
            continue;
        }
        let sub = composited.view(ix0, iy0, ix1 - ix0, iy1 - iy0).to_image();
        let cs = select_patch_colorspace(doc, page_index, &cluster_pt, &sub);

        let exact_x0_pt = ix0 as f64 / sx;
        let exact_y0_pt = iy0 as f64 / sy;
        let exact_x1_pt = ix1 as f64 / sx;
        let exact_y1_pt = iy1 as f64 / sy;

        let raw_samples: Vec<u8> = if cs == "DeviceGray" {
            sub.pixels()
                .map(|p| {
                    (0.299 * p.0[0] as f32 + 0.587 * p.0[1] as f32 + 0.114 * p.0[2] as f32)
                        .round()
                        .clamp(0.0, 255.0) as u8
                })
                .collect()
        } else {
            sub.into_raw()
        };

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw_samples)
            .map_err(|e| PdfCoreError::Scan(format!("Flate compress failed: {e}")))?;
        let flate_bytes = enc
            .finish()
            .map_err(|e| PdfCoreError::Scan(format!("Flate finish failed: {e}")))?;

        let patch_xobj_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => (ix1 - ix0) as i64,
                "Height" => (iy1 - iy0) as i64,
                "ColorSpace" => cs,
                "BitsPerComponent" => 8,
                "Filter" => "FlateDecode",
            },
            flate_bytes,
        ));

        let xname = format!("ImScanPatch{}", patch_xobj_id.0);
        xdict.set(xname.as_bytes().to_vec(), Object::Reference(patch_xobj_id));

        let bl = viewport.page_to_pdf(PagePoint::new(exact_x0_pt, exact_y1_pt));
        let br = viewport.page_to_pdf(PagePoint::new(exact_x1_pt, exact_y1_pt));
        let tl = viewport.page_to_pdf(PagePoint::new(exact_x0_pt, exact_y0_pt));
        let a = br.x - bl.x;
        let b = br.y - bl.y;
        let c = tl.x - bl.x;
        let d = tl.y - bl.y;

        overlay_ops.push(Operation::new("q", vec![]));
        overlay_ops.push(Operation::new(
            "cm",
            vec![a.into(), b.into(), c.into(), d.into(), bl.x.into(), bl.y.into()],
        ));
        overlay_ops.push(Operation::new("Do", vec![Object::Name(xname.into_bytes())]));
        overlay_ops.push(Operation::new("Q", vec![]));
    }

    res.set("XObject", Object::Dictionary(xdict));
    if let Ok(pdict) = doc.get_dictionary_mut(page_id) {
        pdict.set("Resources", Object::Dictionary(res));
    }

    isolate_page_initial_graphics_state(doc, page_id);
    let stream_ids = get_page_content_stream_ids(doc, page_id);
    let overlay_bytes = Content {
        operations: overlay_ops,
    }
    .encode()
    .map_err(|e| PdfCoreError::Scan(format!("Encode patch Do stream failed: {e}")))?;
    let new_stream_id = doc.add_object(Stream::new(Dictionary::new(), overlay_bytes));

    let mut new_contents: Vec<Object> = stream_ids.into_iter().map(Object::Reference).collect();
    new_contents.push(Object::Reference(new_stream_id));
    if let Ok(pdict) = doc.get_dictionary_mut(page_id) {
        pdict.set("Contents", Object::Array(new_contents));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use crate::document::{
        BlockContent, BlockEngineKind, BlockId, ColorRgba, EditCapability, EditableBlock, RichSpan,
        ScanRepairParams, SourceAnchor, TextAlignment,
    };
    use crate::geometry::{ParagraphGeometry, RectPt};
    use crate::scan::{inpaint_telea_patch, OcrBackend, TractPaddleOcr};
    use crate::typography::{shape_paragraph, FontCatalog};
    use image::{Rgb, RgbImage};
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    fn make_warm_grainy_paper(w: u32, h: u32, seed: u64) -> RgbImage {
        let mut img = RgbImage::new(w, h);
        let mut s = seed.wrapping_add(0x9E3779B97F4A7C15);
        for y in 0..h {
            for x in 0..w {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let noise = (((s >> 33) as i32 % 7) - 3) as f32;
                let base =
                    244.0 - (x as f32 / w as f32) * 10.0 - (y as f32 / h as f32) * 5.0 + noise;
                let r = (base + 3.0).clamp(0.0, 255.0) as u8;
                let g = (base + 1.0).clamp(0.0, 255.0) as u8;
                let b = (base - 5.0).clamp(0.0, 255.0) as u8;
                img.put_pixel(x, y, Rgb([r, g, b]));
            }
        }
        img
    }

    fn blend_rgba_onto_rgb(dst: &mut RgbImage, src: &RgbaImage, ox: u32, oy: u32) {
        for y in 0..src.height() {
            for x in 0..src.width() {
                let px = ox + x;
                let py = oy + y;
                if px < dst.width() && py < dst.height() {
                    let sp = src.get_pixel(x, y).0;
                    let a = sp[3] as f32 / 255.0;
                    if a > 0.001 {
                        let dp = dst.get_pixel(px, py).0;
                        let r = (dp[0] as f32 * (1.0 - a) + sp[0] as f32 * a).round() as u8;
                        let g = (dp[1] as f32 * (1.0 - a) + sp[1] as f32 * a).round() as u8;
                        let b = (dp[2] as f32 * (1.0 - a) + sp[2] as f32 * a).round() as u8;
                        dst.put_pixel(px, py, Rgb([r, g, b]));
                    }
                }
            }
        }
    }

    #[test]
    fn test_pure_rust_tract_ocr_recognizes_chinese_and_english_scan() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let mut scan_img = make_warm_grainy_paper(760, 240, 42);

        let spans = vec![RichSpan {
            text: "合同编号 SCAN-2026\n租金人民币捌仟伍佰元整".to_string(),
            font_family: "SimSun".to_string(),
            font_size_pt: 15.0,
            color: ColorRgba::rgb(35, 36, 40),
            bold: false,
            italic: false,
        }];
        let layout = shape_paragraph(
            &mut catalog,
            &spans,
            RectPt::new(0.0, 0.0, 340.0, 90.0),
            1.5,
            TextAlignment::Left,
        );
        let rendered = rasterize_layout_to_rgba(&mut catalog, &layout, 144.0, 0.45, 42);
        blend_rgba_onto_rgb(&mut scan_img, &rendered, 40, 36);

        let models_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("assets")
            .join("models");
        let ocr = TractPaddleOcr::from_model_dir(&models_dir).unwrap();
        let (boxes, timings) = ocr.detect_and_recognize(&scan_img).unwrap();
        assert!(!boxes.is_empty(), "Pure-Rust OCR detected 0 text boxes");
        let all_text: String = boxes
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            all_text.contains("合同") || all_text.contains("租金") || all_text.contains("人民币"),
            "Expected Chinese text in OCR output, got: {all_text}"
        );
        assert!(
            all_text.contains("2026") || all_text.contains("SCAN"),
            "Expected English/digits in OCR output, got: {all_text}"
        );
        assert!(timings.detect_ms + timings.recognize_ms < 15_000);
    }

    #[test]
    fn test_telea_inpaint_preserves_gradient_and_ruled_table_line() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let mut patch = make_warm_grainy_paper(420, 120, 99);

        for y in 92..94 {
            for x in 10..410 {
                patch.put_pixel(x, y, Rgb([60, 62, 68]));
            }
        }
        let layout = shape_paragraph(
            &mut catalog,
            &[RichSpan {
                text: "待擦除原文字".to_string(),
                font_family: "SimHei".to_string(),
                font_size_pt: 16.0,
                color: ColorRgba::rgb(28, 30, 34),
                bold: true,
                italic: false,
            }],
            RectPt::new(0.0, 0.0, 200.0, 45.0),
            1.2,
            TextAlignment::Left,
        );
        let glyphs_rgba = rasterize_layout_to_rgba(&mut catalog, &layout, 144.0, 0.3, 99);
        blend_rgba_onto_rgb(&mut patch, &glyphs_rgba, 50, 35);

        let repaired = inpaint_telea_patch(&patch, (40, 25, 320, 102), 2, true, 99);
        let mut min_text_band_luma = 255.0f32;
        for x in 55..220 {
            let p = repaired.clean_rgb.get_pixel(x, 55).0;
            let luma = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
            min_text_band_luma = min_text_band_luma.min(luma);
        }
        assert!(
            min_text_band_luma > 195.0,
            "Old stroke was not erased cleanly, min luma = {min_text_band_luma}"
        );

        let mut line_luma_sum = 0.0f32;
        for x in 80..180 {
            let p = repaired.clean_rgb.get_pixel(x, 92).0;
            line_luma_sum += 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
        }
        let avg_line_luma = line_luma_sum / 100.0;
        assert!(
            avg_line_luma < 120.0,
            "Table border line was destroyed by inpainting, avg luma = {avg_line_luma}"
        );
    }

    #[test]
    fn test_ten_consecutive_scan_edits_zero_cumulative_degradation() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let mut immutable_source = make_warm_grainy_paper(600, 300, 777);
        let orig_layout = shape_paragraph(
            &mut catalog,
            &[RichSpan {
                text: "原始扫描段落内容".to_string(),
                font_family: "SimSun".to_string(),
                font_size_pt: 14.0,
                color: ColorRgba::rgb(40, 40, 44),
                bold: false,
                italic: false,
            }],
            RectPt::new(0.0, 0.0, 260.0, 50.0),
            1.3,
            TextAlignment::Left,
        );
        let orig_rgba = rasterize_layout_to_rgba(&mut catalog, &orig_layout, 144.0, 0.5, 777);
        blend_rgba_onto_rgb(&mut immutable_source, &orig_rgba, 60, 60);

        let orig_rect = RectPt::new(25.0, 25.0, 220.0, 75.0);
        let make_scan_block =
            |cat: &mut FontCatalog, txt: &str, ver: u64| -> (EditableBlock, ParagraphLayout) {
                let spans = vec![RichSpan {
                    text: txt.to_string(),
                    font_family: "SimSun".to_string(),
                    font_size_pt: 14.0,
                    color: ColorRgba::rgb(40, 40, 44),
                    bold: false,
                    italic: false,
                }];
                let geom = ParagraphGeometry::from_page_rect(orig_rect);
                let lay = shape_paragraph(cat, &spans, geom.local_bounds, 1.3, TextAlignment::Left);
                let content = BlockContent::Text {
                    spans,
                    line_height_factor: 1.3,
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
                        ocr_confidence: 0.98,
                    },
                    original_content: content.clone(),
                    original_geometry: geom,
                    current: content,
                    geometry: geom,
                    scan_params: ScanRepairParams::default(),
                    synthesized_patch: None,
                    z_order: ver,
                    dirty: true,
                    version: ver,
                };
                (blk, lay)
            };

        let (b_direct, l_direct) = make_scan_block(&mut catalog, "第10次最终修订版", 1);
        let img_direct = render_scan_edits_preview_from_source(
            &immutable_source,
            300.0,
            150.0,
            &[(&b_direct, Some(&l_direct))],
            &mut catalog,
        );

        let mut img_tenth = immutable_source.clone();
        for step in 1..=10 {
            let label = if step == 10 {
                "第10次最终修订版".to_string()
            } else {
                format!("中间草稿第{step}版修订文字较长")
            };
            let (b_step, l_step) = make_scan_block(&mut catalog, &label, step);
            img_tenth = render_scan_edits_preview_from_source(
                &immutable_source,
                300.0,
                150.0,
                &[(&b_step, Some(&l_step))],
                &mut catalog,
            );
        }

        assert_eq!(img_direct.as_raw(), img_tenth.as_raw());
    }

    #[test]
    fn test_overlapping_scan_blocks_deterministic_z_order_and_flate_xobject() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let source_rgb = make_warm_grainy_paper(400, 200, 123);

        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let gray_samples: Vec<u8> = source_rgb
            .pixels()
            .map(|p| ((p.0[0] as u16 + p.0[1] as u16 + p.0[2] as u16) / 3) as u8)
            .collect();
        let im_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 400,
                "Height" => 200,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
            },
            gray_samples,
        ));
        let res_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "ImShared" => im_id },
        });
        let draw_im = Content {
            operations: vec![
                Operation::new("q", vec![]),
                Operation::new(
                    "cm",
                    vec![400.into(), 0.into(), 0.into(), 200.into(), 0.into(), 0.into()],
                ),
                Operation::new("Do", vec!["ImShared".into()]),
                Operation::new("Q", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let c1 = doc.add_object(Stream::new(dictionary! {}, draw_im.clone()));
        let c2 = doc.add_object(Stream::new(dictionary! {}, draw_im));
        let p1 = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 400.into(), 200.into()],
            "Resources" => res_id, "Contents" => c1,
        });
        let p2 = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 400.into(), 200.into()],
            "Resources" => res_id, "Contents" => c2,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![p1.into(), p2.into()], "Count" => 2 },
            ),
        );
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);

        let r1 = RectPt::new(30.0, 30.0, 220.0, 80.0);
        let r2 = RectPt::new(60.0, 40.0, 260.0, 95.0);
        let make_blk = |cat: &mut FontCatalog, id: u64, r: RectPt, txt: &str, z: u64| {
            let spans = vec![RichSpan {
                text: txt.to_string(),
                font_family: "SimHei".to_string(),
                font_size_pt: 16.0,
                color: ColorRgba::rgb(20, 20, 20),
                bold: true,
                italic: false,
            }];
            let g = ParagraphGeometry::from_page_rect(r);
            let lay = shape_paragraph(cat, &spans, g.local_bounds, 1.2, TextAlignment::Left);
            let c = BlockContent::Text {
                spans,
                line_height_factor: 1.2,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            };
            (
                EditableBlock {
                    id: BlockId(id),
                    engine: BlockEngineKind::ScannedImage,
                    capability: EditCapability::ScanEditable,
                    source: SourceAnchor::ScanRegion {
                        page_index: 0,
                        original_bounds: r,
                        hidden_ocr_glyph_ids: vec![],
                        ocr_confidence: 0.99,
                    },
                    original_content: c.clone(),
                    original_geometry: g,
                    current: c,
                    geometry: g,
                    scan_params: ScanRepairParams::default(),
                    synthesized_patch: None,
                    z_order: z,
                    dirty: true,
                    version: 1,
                },
                lay,
            )
        };
        let (b1, l1) = make_blk(&mut catalog, 1, r1, "底层文字", 1);
        let (b2, l2) = make_blk(&mut catalog, 2, r2, "顶层覆盖文字", 2);

        composite_scan_edits_onto_page(
            &mut doc,
            0,
            &source_rgb,
            &[(&b1, Some(&l1)), (&b2, Some(&l2))],
            &mut catalog,
        )
        .unwrap();

        let mut found_patch_xobj = false;
        for (_, obj) in &doc.objects {
            if let Object::Stream(s) = obj {
                if s.dict.get(b"Subtype").ok().and_then(|o| o.as_name().ok()) == Some(b"Image")
                    && s.dict.get(b"Filter").ok().and_then(|o| o.as_name().ok())
                        == Some(b"FlateDecode")
                {
                    let raw = s.decompressed_content().unwrap();
                    assert!(
                        !raw.starts_with(b"\x89PNG"),
                        "Must emit raw PDF samples, not PNG file bytes!"
                    );
                    found_patch_xobj = true;
                }
            }
        }
        assert!(
            found_patch_xobj,
            "Expected /FlateDecode PDF Image XObject patch on Page 1"
        );
    }

    #[test]
    fn test_r2_offpage_marquee_hybrid_gray_rgb_and_nonidentity_ctm() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let warm_rgb = make_warm_grainy_paper(300, 421, 55);

        // Build a page with BOTH a tiny /DeviceGray logo XObject AND a warm RGB scan + persistent unclosed `1 0 0 1 80 50 cm`!
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let gray_logo = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 8, "Height" => 8,
                "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8,
            },
            vec![128u8; 64],
        ));
        let rgb_scan = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 300, "Height" => 421,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
            },
            warm_rgb.as_raw().clone(),
        ));
        let res_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "ImLogoGray" => gray_logo, "ImMainRgb" => rgb_scan },
        });
        // Note: leaves persistent non-identity `1 0 0 1 80 50 cm` open at end of stream (R2-M9)!
        let ops = Content {
            operations: vec![
                Operation::new("q", vec![]),
                Operation::new(
                    "cm",
                    vec![595.into(), 0.into(), 0.into(), 842.into(), 0.into(), 0.into()],
                ),
                Operation::new("Do", vec![Object::Name(b"ImMainRgb".to_vec())]),
                Operation::new("Q", vec![]),
                Operation::new(
                    "cm",
                    vec![1.into(), 0.into(), 0.into(), 1.into(), 80.into(), 50.into()],
                ),
            ],
        }
        .encode()
        .unwrap();
        let cid = doc.add_object(Stream::new(Dictionary::new(), ops));
        let pid = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_id, "Contents" => cid,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![pid.into()], "Count" => 1 },
            ),
        );
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);

        // 1. R2-M7: Off-page scan block beyond right/bottom boundary MUST NOT panic!
        let off_rect = RectPt::new(700.0, 900.0, 820.0, 960.0);
        let off_blk = EditableBlock {
            id: BlockId(91),
            engine: BlockEngineKind::ScannedImage,
            capability: EditCapability::ScanEditable,
            source: SourceAnchor::ScanRegion {
                page_index: 0,
                original_bounds: off_rect,
                hidden_ocr_glyph_ids: vec![],
                ocr_confidence: 1.0,
            },
            original_content: BlockContent::Deleted,
            original_geometry: ParagraphGeometry::from_page_rect(off_rect),
            current: BlockContent::Deleted,
            geometry: ParagraphGeometry::from_page_rect(off_rect),
            scan_params: ScanRepairParams::default(),
            synthesized_patch: None,
            z_order: 1,
            dirty: true,
            version: 1,
        };
        composite_scan_edits_onto_page(&mut doc, 0, &warm_rgb, &[(&off_blk, None)], &mut catalog)
            .unwrap();

        // 2. R2-M8 + R2-M9: Composite red replacement text at x=60..220, y=100..140 on the warm RGB scan!
        // Must stay /DeviceRGB (not converted to /DeviceGray by ImLogoGray!) AND land at x=60..220 (not shifted +80,+50 by persistent cm!)
        let edit_rect = RectPt::new(60.0, 100.0, 220.0, 140.0);
        let spans = vec![RichSpan {
            text: "彩色扫描修复".to_string(),
            font_family: "SimHei".to_string(),
            font_size_pt: 18.0,
            color: ColorRgba::rgb(210, 15, 15),
            bold: true,
            italic: false,
        }];
        let lay = shape_paragraph(
            &mut catalog,
            &spans,
            RectPt::new(0.0, 0.0, 160.0, 40.0),
            1.3,
            TextAlignment::Left,
        );
        let content = BlockContent::Text {
            spans,
            line_height_factor: 1.3,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let valid_blk = EditableBlock {
            id: BlockId(92),
            engine: BlockEngineKind::ScannedImage,
            capability: EditCapability::ScanEditable,
            source: SourceAnchor::ScanRegion {
                page_index: 0,
                original_bounds: edit_rect,
                hidden_ocr_glyph_ids: vec![],
                ocr_confidence: 0.99,
            },
            original_content: content.clone(),
            original_geometry: ParagraphGeometry::from_page_rect(edit_rect),
            current: content,
            geometry: ParagraphGeometry::from_page_rect(edit_rect),
            scan_params: ScanRepairParams {
                scan_realism: 0.0,
                ..Default::default()
            },
            synthesized_patch: None,
            z_order: 2,
            dirty: true,
            version: 1,
        };
        composite_scan_edits_onto_page(
            &mut doc,
            0,
            &warm_rgb,
            &[(&valid_blk, Some(&lay))],
            &mut catalog,
        )
        .unwrap();

        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();
        let rendered =
            crate::rendering::PageRenderer::render_full_page_pdf_bytes(&pdf_bytes, 0, 72.0)
                .unwrap();
        let mut saw_red_at_intended_coords = false;
        for y in 100..138 {
            for x in 60..138 {
                let idx = ((y * rendered.width + x) * 4) as usize;
                if rendered.pixels[idx] > 165 && rendered.pixels[idx + 1] < 80 {
                    saw_red_at_intended_coords = true;
                    break;
                }
            }
        }
        assert!(
            saw_red_at_intended_coords,
            "R2-M8/M9 failure: red scan replacement was converted to grayscale or shifted by persistent page CTM!"
        );
    }
}
