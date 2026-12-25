use image::RgbImage;
use crate::document::ColorRgba;

#[derive(Debug, Clone, Copy)]
pub struct InkPaperSample {
    pub ink_color: ColorRgba,
    pub paper_color: ColorRgba,
    pub paper_noise_std: f32,
    pub is_bold: bool,
}

fn median_u8(vals: &mut [u8]) -> u8 {
    if vals.is_empty() {
        return 128;
    }
    vals.sort_unstable();
    vals[vals.len() / 2]
}

pub fn sample_deep_ink_and_paper(crop: &RgbImage) -> InkPaperSample {
    let (w, h) = (crop.width() as usize, crop.height() as usize);
    if w < 2 || h < 2 {
        return InkPaperSample {
            ink_color: ColorRgba::rgb(35, 35, 38),
            paper_color: ColorRgba::rgb(246, 244, 238),
            paper_noise_std: 3.0,
            is_bold: false,
        };
    }

    let mut br = Vec::with_capacity(2 * (w + h));
    let mut bg = Vec::with_capacity(2 * (w + h));
    let mut bb = Vec::with_capacity(2 * (w + h));
    for x in 0..w {
        let top = crop.get_pixel(x as u32, 0).0;
        let bot = crop.get_pixel(x as u32, (h - 1) as u32).0;
        br.push(top[0]);
        bg.push(top[1]);
        bb.push(top[2]);
        br.push(bot[0]);
        bg.push(bot[1]);
        bb.push(bot[2]);
    }
    for y in 0..h {
        let l = crop.get_pixel(0, y as u32).0;
        let r = crop.get_pixel((w - 1) as u32, y as u32).0;
        br.push(l[0]);
        bg.push(l[1]);
        bb.push(l[2]);
        br.push(r[0]);
        bg.push(r[1]);
        bb.push(r[2]);
    }

    let pr = median_u8(&mut br);
    let pg = median_u8(&mut bg);
    let pb = median_u8(&mut bb);
    let paper_luma = 0.299 * pr as f32 + 0.587 * pg as f32 + 0.114 * pb as f32;

    let total = w * h;
    let mut contrast_grid = vec![0.0f32; total];
    let mut scored: Vec<(f32, [u8; 3])> = Vec::with_capacity(total);
    let mut bg_lumas: Vec<f32> = Vec::new();
    let mut dark_mid_count = 0usize;
    let mut total_mid_count = 0usize;

    let y_mid_lo = h / 5;
    let y_mid_hi = (h * 4 / 5).max(y_mid_lo + 1);

    for y in 0..h {
        for x in 0..w {
            let p = crop.get_pixel(x as u32, y as u32).0;
            let luma = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
            let diff = (luma - paper_luma).abs();
            contrast_grid[y * w + x] = diff;
            scored.push((diff, p));
            if diff <= 14.0 {
                bg_lumas.push(luma);
            }
            if y >= y_mid_lo && y < y_mid_hi {
                total_mid_count += 1;
                if diff > 24.0 {
                    dark_mid_count += 1;
                }
            }
        }
    }

    // R2-M7: Exclude full-span table lines and overlapping saturated official seals (`公章`)
    // whenever genuine neutral dark/light text strokes exist in the crop!
    let mut row_is_rule = vec![false; h];
    if w >= 20 && h >= 8 {
        for y in 0..h {
            let dark_cols = (0..w).filter(|&x| contrast_grid[y * w + x] > 22.0).count();
            if dark_cols * 100 >= w * 72 {
                row_is_rule[y] = true;
            }
        }
    }
    let mut col_is_rule = vec![false; w];
    if h >= 16 && w >= 8 {
        for x in 0..w {
            let dark_rows = (0..h).filter(|&y| contrast_grid[y * w + x] > 22.0).count();
            if dark_rows * 100 >= h * 72 {
                col_is_rule[x] = true;
            }
        }
    }

    let mut neutral_fg: Vec<(f32, [u8; 3])> = Vec::new();
    let mut non_rule_fg: Vec<(f32, [u8; 3])> = Vec::new();
    for y in 0..h {
        if row_is_rule[y] {
            continue;
        }
        for x in 0..w {
            if col_is_rule[x] {
                continue;
            }
            let diff = contrast_grid[y * w + x];
            if diff < 18.0 {
                continue;
            }
            let p = crop.get_pixel(x as u32, y as u32).0;
            non_rule_fg.push((diff, p));
            let cmax = p[0].max(p[1]).max(p[2]);
            let cmin = p[0].min(p[1]).min(p[2]);
            if cmax - cmin <= 42 {
                neutral_fg.push((diff, p));
            }
        }
    }

    let pick_median_from_top = |mut cands: Vec<(f32, [u8; 3])>| -> ColorRgba {
        cands.sort_by(|a, b| a.0.total_cmp(&b.0));
        let k = (cands.len() * 35 / 100).max(8).min(cands.len());
        let slice = &cands[cands.len() - k..];
        let mut ir: Vec<u8> = slice.iter().map(|s| s.1[0]).collect();
        let mut ig: Vec<u8> = slice.iter().map(|s| s.1[1]).collect();
        let mut ib: Vec<u8> = slice.iter().map(|s| s.1[2]).collect();
        ColorRgba::rgb(median_u8(&mut ir), median_u8(&mut ig), median_u8(&mut ib))
    };

    let ink_color = if neutral_fg.len() >= 12 {
        pick_median_from_top(neutral_fg)
    } else if non_rule_fg.len() >= 8 {
        pick_median_from_top(non_rule_fg)
    } else {
        scored.sort_by(|a, b| a.0.total_cmp(&b.0));
        let top_k = (total * 3 / 100).max(8).min(total);
        let core_slice = &scored[total - top_k..];
        if core_slice.last().is_some_and(|s| s.0 >= 18.0) {
            let mut ir: Vec<u8> = core_slice.iter().map(|s| s.1[0]).collect();
            let mut ig: Vec<u8> = core_slice.iter().map(|s| s.1[1]).collect();
            let mut ib: Vec<u8> = core_slice.iter().map(|s| s.1[2]).collect();
            ColorRgba::rgb(median_u8(&mut ir), median_u8(&mut ig), median_u8(&mut ib))
        } else if paper_luma >= 128.0 {
            ColorRgba::rgb(36, 36, 40)
        } else {
            ColorRgba::rgb(240, 240, 240)
        }
    };

    let noise_std = if bg_lumas.len() >= 8 {
        let mean = bg_lumas.iter().sum::<f32>() / bg_lumas.len() as f32;
        let var = bg_lumas.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>()
            / bg_lumas.len() as f32;
        var.sqrt().clamp(0.8, 14.0)
    } else {
        2.6
    };

    let is_bold = total_mid_count > 0 && (dark_mid_count as f32 / total_mid_count as f32) > 0.37;

    InkPaperSample {
        ink_color,
        paper_color: ColorRgba::rgb(pr, pg, pb),
        paper_noise_std: noise_std,
        is_bold,
    }
}

fn separable_morph_close_rgb(img: &RgbImage, radius: usize) -> Vec<[u8; 3]> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let raw = img.as_raw();
    let mut tmp = vec![[0u8; 3]; w * h];
    let mut dilated = vec![[0u8; 3]; w * h];
    let mut eroded = vec![[0u8; 3]; w * h];

    // 1. Dilate (max) horizontally then vertically
    for y in 0..h {
        for x in 0..w {
            let x0 = x.saturating_sub(radius);
            let x1 = (x + radius).min(w - 1);
            let mut mx = [0u8; 3];
            for xx in x0..=x1 {
                let base = (y * w + xx) * 3;
                mx[0] = mx[0].max(raw[base]);
                mx[1] = mx[1].max(raw[base + 1]);
                mx[2] = mx[2].max(raw[base + 2]);
            }
            tmp[y * w + x] = mx;
        }
    }
    for y in 0..h {
        let y0 = y.saturating_sub(radius);
        let y1 = (y + radius).min(h - 1);
        for x in 0..w {
            let mut mx = [0u8; 3];
            for yy in y0..=y1 {
                let p = tmp[yy * w + x];
                mx[0] = mx[0].max(p[0]);
                mx[1] = mx[1].max(p[1]);
                mx[2] = mx[2].max(p[2]);
            }
            dilated[y * w + x] = mx;
        }
    }

    // 2. Erode (min) horizontally then vertically
    for y in 0..h {
        for x in 0..w {
            let x0 = x.saturating_sub(radius);
            let x1 = (x + radius).min(w - 1);
            let mut mn = [255u8; 3];
            for xx in x0..=x1 {
                let p = dilated[y * w + xx];
                mn[0] = mn[0].min(p[0]);
                mn[1] = mn[1].min(p[1]);
                mn[2] = mn[2].min(p[2]);
            }
            tmp[y * w + x] = mn;
        }
    }
    for y in 0..h {
        let y0 = y.saturating_sub(radius);
        let y1 = (y + radius).min(h - 1);
        for x in 0..w {
            let mut mn = [255u8; 3];
            for yy in y0..=y1 {
                let p = tmp[yy * w + x];
                mn[0] = mn[0].min(p[0]);
                mn[1] = mn[1].min(p[1]);
                mn[2] = mn[2].min(p[2]);
            }
            eroded[y * w + x] = mn;
        }
    }

    eroded
}

pub fn build_stroke_and_line_masks(
    patch: &RgbImage,
    inner_erase_rect: (u32, u32, u32, u32),
    dilation_px: u8,
    protect_lines: bool,
) -> (Vec<u8>, f32) {
    let (pw, ph) = (patch.width() as usize, patch.height() as usize);
    let sample = sample_deep_ink_and_paper(patch);
    let bg_est = separable_morph_close_rgb(patch, 11);

    let ex0 = (inner_erase_rect.0 as usize).clamp(1, pw.saturating_sub(2));
    let ey0 = (inner_erase_rect.1 as usize).clamp(1, ph.saturating_sub(2));
    let ex1 = (inner_erase_rect.2 as usize).clamp(ex0 + 1, pw.saturating_sub(1));
    let ey1 = (inner_erase_rect.3 as usize).clamp(ey0 + 1, ph.saturating_sub(1));

    let thresh = (sample.paper_noise_std * 2.3).max(15.0);
    let mut raw_dark = vec![0u8; pw * ph];

    for y in 0..ph {
        for x in 0..pw {
            let p = patch.get_pixel(x as u32, y as u32).0;
            let bg = bg_est[y * pw + x];
            let d = (p[0].abs_diff(bg[0]))
                .max(p[1].abs_diff(bg[1]))
                .max(p[2].abs_diff(bg[2])) as f32;
            if d > thresh {
                raw_dark[y * pw + x] = 1;
            }
        }
    }

    // Detect continuous horizontal / vertical ruled table lines across the patch
    let mut protected = vec![false; pw * ph];
    if protect_lines && pw >= 24 && ph >= 12 {
        let min_h_run = (pw * 55 / 100).max(36);
        for y in 2..(ph - 2) {
            let mut run_start = None;
            for x in 0..=pw {
                let is_dark = x < pw && raw_dark[y * pw + x] > 0;
                if is_dark && run_start.is_none() {
                    run_start = Some(x);
                } else if !is_dark {
                    if let Some(s) = run_start {
                        if x - s >= min_h_run {
                            // Verify line is thin (<= 5px vertically across majority of run)
                            let thin_cols = (s..x)
                                .filter(|&xx| {
                                    let up = y >= 4 && raw_dark[(y - 4) * pw + xx] == 0;
                                    let dn = y + 4 < ph && raw_dark[(y + 4) * pw + xx] == 0;
                                    up && dn
                                })
                                .count();
                            if thin_cols * 100 / (x - s) >= 60 {
                                for xx in s..x {
                                    protected[y * pw + xx] = true;
                                }
                            }
                        }
                    }
                    run_start = None;
                }
            }
        }
    }

    // Restrict erase mask strictly to `inner_erase_rect`, excluding protected ruled lines
    let mut mask = vec![0u8; pw * ph];
    for y in ey0..ey1 {
        for x in ex0..ex1 {
            let idx = y * pw + x;
            if raw_dark[idx] > 0 && !protected[idx] {
                mask[idx] = 255;
            }
        }
    }

    // Dilate character stroke mask by `dilation_px` while keeping protected lines & outer border untouched
    let dil = (dilation_px as isize).clamp(0, 6);
    if dil > 0 {
        let prev = mask.clone();
        for y in ey0..ey1 {
            for x in ex0..ex1 {
                if protected[y * pw + x] {
                    continue;
                }
                let mut hit = false;
                'search: for dy in -dil..=dil {
                    for dx in -dil..=dil {
                        if dx * dx + dy * dy <= dil * dil + 1 {
                            let ny = (y as isize + dy).clamp(0, ph as isize - 1) as usize;
                            let nx = (x as isize + dx).clamp(0, pw as isize - 1) as usize;
                            if prev[ny * pw + nx] > 0 {
                                hit = true;
                                break 'search;
                            }
                        }
                    }
                }
                if hit {
                    mask[y * pw + x] = 255;
                }
            }
        }
    }

    (mask, sample.paper_noise_std)
}
