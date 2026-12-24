use std::collections::VecDeque;
use image::{imageops::FilterType, RgbImage};
use tract_onnx::prelude::*;

use crate::geometry::RectPt;

pub fn prepare_dbnet_input(image: &RgbImage, max_side: u32) -> (Tensor, usize, usize) {
    let (orig_w, orig_h) = (image.width().max(1), image.height().max(1));
    let longest = orig_w.max(orig_h);
    let ratio = if longest > max_side {
        max_side as f32 / longest as f32
    } else {
        1.0
    };
    let det_w = (((orig_w as f32 * ratio) / 32.0).round() as u32 * 32).max(32);
    let det_h = (((orig_h as f32 * ratio) / 32.0).round() as u32 * 32).max(32);

    let resized = if det_w == orig_w && det_h == orig_h {
        image.clone()
    } else {
        image::imageops::resize(image, det_w, det_h, FilterType::Triangle)
    };

    let (w, h) = (det_w as usize, det_h as usize);
    let mean = [0.485f32, 0.456, 0.406];
    let std = [0.229f32, 0.224, 0.225];
    let mut chw = vec![0.0f32; 3 * h * w];
    let plane = h * w;

    for y in 0..h {
        for x in 0..w {
            let p = resized.get_pixel(x as u32, y as u32).0;
            // PaddleOCR expects BGR channel order
            let b = (p[2] as f32 / 255.0 - mean[0]) / std[0];
            let g = (p[1] as f32 / 255.0 - mean[1]) / std[1];
            let r = (p[0] as f32 / 255.0 - mean[2]) / std[2];
            let idx = y * w + x;
            chw[idx] = b;
            chw[plane + idx] = g;
            chw[2 * plane + idx] = r;
        }
    }

    let tensor = tract_ndarray::Array4::from_shape_vec((1, 3, h, w), chw)
        .expect("valid CHW shape")
        .into_tensor();
    (tensor, w, h)
}

pub fn postprocess_dbnet_heatmap(
    prob_map: &[f32],
    map_w: usize,
    map_h: usize,
    orig_w: u32,
    orig_h: u32,
) -> Vec<RectPt> {
    if prob_map.len() < map_w * map_h || map_w == 0 || map_h == 0 {
        return Vec::new();
    }

    let thresh = 0.30f32;
    let box_thresh = 0.48f32;
    let mut visited = vec![false; map_w * map_h];
    let mut boxes: Vec<RectPt> = Vec::new();
    let mut queue = VecDeque::new();

    let scale_x = orig_w as f64 / map_w as f64;
    let scale_y = orig_h as f64 / map_h as f64;

    for sy in 0..map_h {
        for sx in 0..map_w {
            let start = sy * map_w + sx;
            if visited[start] || prob_map[start] < thresh {
                continue;
            }

            visited[start] = true;
            queue.push_back((sx, sy));

            let mut min_x = sx;
            let mut max_x = sx;
            let mut min_y = sy;
            let mut max_y = sy;
            let mut sum_prob = 0.0f32;
            let mut count = 0usize;

            while let Some((cx, cy)) = queue.pop_front() {
                let idx = cy * map_w + cx;
                sum_prob += prob_map[idx];
                count += 1;
                min_x = min_x.min(cx);
                max_x = max_x.max(cx);
                min_y = min_y.min(cy);
                max_y = max_y.max(cy);

                for (nx, ny) in [
                    (cx.wrapping_sub(1), cy),
                    (cx + 1, cy),
                    (cx, cy.wrapping_sub(1)),
                    (cx, cy + 1),
                ] {
                    if nx < map_w && ny < map_h {
                        let nidx = ny * map_w + nx;
                        if !visited[nidx] && prob_map[nidx] >= thresh {
                            visited[nidx] = true;
                            queue.push_back((nx, ny));
                        }
                    }
                }
            }

            let bw = (max_x - min_x + 1) as f64;
            let bh = (max_y - min_y + 1) as f64;
            if count < 10 || bh < 2.0 || bw < 3.0 {
                continue;
            }
            if (sum_prob / count as f32) < box_thresh {
                continue;
            }

            // Unclip DBNet shrunk text core polygon
            let pad_y = (bh * 0.48).max(2.5);
            let pad_x = (bh * 0.65).max(3.5);
            let rx0 = ((min_x as f64 - pad_x) * scale_x).clamp(0.0, orig_w as f64 - 1.0);
            let ry0 = ((min_y as f64 - pad_y) * scale_y).clamp(0.0, orig_h as f64 - 1.0);
            let rx1 = (((max_x + 1) as f64 + pad_x) * scale_x).clamp(rx0 + 1.0, orig_w as f64);
            let ry1 = (((max_y + 1) as f64 + pad_y) * scale_y).clamp(ry0 + 1.0, orig_h as f64);

            boxes.push(RectPt::new(rx0, ry0, rx1, ry1));
        }
    }

    // Sort top-to-bottom, left-to-right and merge same-line horizontal word fragments
    boxes.sort_by(|a, b| {
        let ay = 0.5 * (a.y0 + a.y1);
        let by = 0.5 * (b.y0 + b.y1);
        let h = a.height().min(b.height());
        if (ay - by).abs() <= h * 0.45 {
            a.x0.total_cmp(&b.x0)
        } else {
            ay.total_cmp(&by)
        }
    });

    let mut merged: Vec<RectPt> = Vec::new();
    for b in boxes {
        if let Some(prev) = merged.last_mut() {
            let py = 0.5 * (prev.y0 + prev.y1);
            let by = 0.5 * (b.y0 + b.y1);
            let h = prev.height().min(b.height());
            let h_gap = b.x0 - prev.x1;
            if (py - by).abs() <= h * 0.45 && h_gap <= h * 1.35 && h_gap >= -h * 0.5 {
                *prev = prev.union(&b);
                continue;
            }
        }
        merged.push(b);
    }

    merged
}
