use std::cmp::Ordering;
use std::collections::BinaryHeap;

use image::{Rgb, RgbImage};

use super::mask::build_stroke_and_line_masks;

#[derive(Debug, Clone)]
pub struct InpaintedPatch {
    pub clean_rgb: RgbImage,
    pub paper_noise_std: f32,
}

const KNOWN: u8 = 0;
const BAND: u8 = 1;
const INSIDE: u8 = 2;

#[derive(Copy, Clone)]
struct HeapItem {
    dist: f32,
    x: usize,
    y: usize,
}

impl Eq for HeapItem {}
impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.dist == other.dist && self.x == other.x && self.y == other.y
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse order for min-heap
        other
            .dist
            .total_cmp(&self.dist)
            .then_with(|| other.y.cmp(&self.y))
            .then_with(|| other.x.cmp(&self.x))
    }
}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn solve_eikonal(d_horiz: f32, d_vert: f32) -> f32 {
    let a = d_horiz.min(d_vert);
    let b = d_horiz.max(d_vert);
    if b >= 1e5 {
        return a + 1.0;
    }
    if (b - a) >= 1.0 {
        a + 1.0
    } else {
        let disc = (2.0 - (b - a) * (b - a)).max(0.0).sqrt();
        0.5 * (a + b + disc)
    }
}

fn splitmix64_gaussian_pair(state: &mut u64) -> (f32, f32) {
    let mut next_u32 = || -> f32 {
        *state = state.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^= z >> 31;
        ((z >> 40) as f32 + 0.5) / ((1u32 << 24) as f32)
    };
    let u1 = next_u32().max(1e-6);
    let u2 = next_u32();
    let mag = (-2.0 * u1.ln()).sqrt();
    let ang = std::f32::consts::TAU * u2;
    (mag * ang.cos(), mag * ang.sin())
}

pub fn inpaint_telea_patch(
    patch: &RgbImage,
    inner_erase_rect: (u32, u32, u32, u32),
    dilation_px: u8,
    protect_lines: bool,
    grain_seed: u64,
) -> InpaintedPatch {
    let (w, h) = (patch.width() as usize, patch.height() as usize);
    if w < 3 || h < 3 {
        return InpaintedPatch {
            clean_rgb: patch.clone(),
            paper_noise_std: 2.0,
        };
    }

    let (mask, noise_std) =
        build_stroke_and_line_masks(patch, inner_erase_rect, dilation_px, protect_lines);

    let mut rgb = vec![[0.0f32; 3]; w * h];
    let mut flags = vec![KNOWN; w * h];
    let mut dist = vec![0.0f32; w * h];

    for y in 0..h {
        for x in 0..w {
            let p = patch.get_pixel(x as u32, y as u32).0;
            let idx = y * w + x;
            rgb[idx] = [p[0] as f32, p[1] as f32, p[2] as f32];
            if mask[idx] > 0 {
                flags[idx] = INSIDE;
                dist[idx] = 1e6;
            }
        }
    }

    let mut heap = BinaryHeap::new();
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if flags[idx] == INSIDE {
                let touches_known = (x > 0 && flags[idx - 1] == KNOWN)
                    || (x + 1 < w && flags[idx + 1] == KNOWN)
                    || (y > 0 && flags[idx - w] == KNOWN)
                    || (y + 1 < h && flags[idx + w] == KNOWN);
                if touches_known {
                    flags[idx] = BAND;
                    dist[idx] = 1.0;
                    heap.push(HeapItem { dist: 1.0, x, y });
                }
            }
        }
    }

    let radius: isize = 4;
    while let Some(item) = heap.pop() {
        let idx = item.y * w + item.x;
        if flags[idx] == KNOWN {
            continue;
        }
        flags[idx] = KNOWN;

        // Weighted Telea propagation from KNOWN neighborhood
        let mut sum = [0.0f32; 3];
        let mut w_sum = 0.0f32;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let d2 = (dx * dx + dy * dy) as f32;
                if d2 > (radius * radius) as f32 {
                    continue;
                }
                let nx = item.x as isize + dx;
                let ny = item.y as isize + dy;
                if nx >= 0 && nx < w as isize && ny >= 0 && ny < h as isize {
                    let nidx = ny as usize * w + nx as usize;
                    if flags[nidx] == KNOWN {
                        let weight = 1.0 / (d2 * (1.0 + (dist[idx] - dist[nidx]).abs()));
                        sum[0] += rgb[nidx][0] * weight;
                        sum[1] += rgb[nidx][1] * weight;
                        sum[2] += rgb[nidx][2] * weight;
                        w_sum += weight;
                    }
                }
            }
        }
        if w_sum > 1e-6 {
            rgb[idx] = [sum[0] / w_sum, sum[1] / w_sum, sum[2] / w_sum];
        }

        for (nx, ny) in [
            (item.x.wrapping_sub(1), item.y),
            (item.x + 1, item.y),
            (item.x, item.y.wrapping_sub(1)),
            (item.x, item.y + 1),
        ] {
            if nx < w && ny < h {
                let nidx = ny * w + nx;
                if flags[nidx] != KNOWN {
                    let left = if nx > 0 && flags[nidx - 1] == KNOWN {
                        dist[nidx - 1]
                    } else {
                        1e6
                    };
                    let right = if nx + 1 < w && flags[nidx + 1] == KNOWN {
                        dist[nidx + 1]
                    } else {
                        1e6
                    };
                    let up = if ny > 0 && flags[nidx - w] == KNOWN {
                        dist[nidx - w]
                    } else {
                        1e6
                    };
                    let down = if ny + 1 < h && flags[nidx + w] == KNOWN {
                        dist[nidx + w]
                    } else {
                        1e6
                    };
                    let new_d = solve_eikonal(left.min(right), up.min(down));
                    if new_d < dist[nidx] {
                        dist[nidx] = new_d;
                    }
                    if flags[nidx] == INSIDE {
                        flags[nidx] = BAND;
                        heap.push(HeapItem {
                            dist: dist[nidx],
                            x: nx,
                            y: ny,
                        });
                    }
                }
            }
        }
    }

    // Restore deterministic seeded paper grain strictly on repaired mask pixels
    let mut rng_state = grain_seed ^ 0xA5A5_5A5A_F0F0_0F0F;
    let mut out = RgbImage::new(w as u32, h as u32);
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let mut c = rgb[idx];
            if mask[idx] > 0 && noise_std > 0.5 {
                let (g_luma, g_chroma) = splitmix64_gaussian_pair(&mut rng_state);
                let luma_delta = g_luma * noise_std * 0.72;
                let chroma_delta = g_chroma * noise_std * 0.18;
                c[0] += luma_delta + chroma_delta;
                c[1] += luma_delta;
                c[2] += luma_delta - chroma_delta;
            }
            out.put_pixel(
                x as u32,
                y as u32,
                Rgb([
                    c[0].round().clamp(0.0, 255.0) as u8,
                    c[1].round().clamp(0.0, 255.0) as u8,
                    c[2].round().clamp(0.0, 255.0) as u8,
                ]),
            );
        }
    }

    InpaintedPatch {
        clean_rgb: out,
        paper_noise_std: noise_std,
    }
}
