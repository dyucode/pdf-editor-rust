use image::{imageops::FilterType, RgbImage};
use tract_onnx::prelude::*;

pub const REC_HEIGHT: usize = 48;
const WIDTH_BUCKETS: [usize; 7] = [128, 256, 384, 512, 768, 1024, 1536];

pub fn choose_rec_bucket(scaled_w: usize) -> usize {
    for &b in &WIDTH_BUCKETS {
        if scaled_w <= b {
            return b;
        }
    }
    ((scaled_w + 127) / 128) * 128
}

pub fn prepare_crnn_input(crop: &RgbImage) -> (Tensor, usize) {
    let cw = crop.width().max(1);
    let ch = crop.height().max(1);
    let scaled_w = ((cw as f32 * REC_HEIGHT as f32 / ch as f32).round() as u32).max(16);
    let bucket_w = choose_rec_bucket(scaled_w as usize);

    let resized = image::imageops::resize(crop, scaled_w, REC_HEIGHT as u32, FilterType::Triangle);
    let plane = REC_HEIGHT * bucket_w;
    // Right-side columns remain 0.0f32 (mid-gray after `(x - 0.5) / 0.5`)
    let mut chw = vec![0.0f32; 3 * plane];

    for y in 0..REC_HEIGHT {
        for x in 0..(scaled_w as usize).min(bucket_w) {
            let p = resized.get_pixel(x as u32, y as u32).0;
            let b = (p[2] as f32 / 255.0 - 0.5) / 0.5;
            let g = (p[1] as f32 / 255.0 - 0.5) / 0.5;
            let r = (p[0] as f32 / 255.0 - 0.5) / 0.5;
            let idx = y * bucket_w + x;
            chw[idx] = b;
            chw[plane + idx] = g;
            chw[2 * plane + idx] = r;
        }
    }

    let tensor = tract_ndarray::Array4::from_shape_vec((1, 3, REC_HEIGHT, bucket_w), chw)
        .expect("valid rec CHW shape")
        .into_tensor();
    (tensor, bucket_w)
}

pub fn decode_ctc_greedy(
    probs: &[f32],
    time_steps: usize,
    num_classes: usize,
    vocab: &[String],
) -> (String, f32) {
    if time_steps == 0 || num_classes == 0 || probs.len() < time_steps * num_classes {
        return (String::new(), 0.0);
    }

    let mut out = String::new();
    let mut conf_sum = 0.0f32;
    let mut conf_count = 0usize;
    let mut prev_idx = 0usize;

    for t in 0..time_steps {
        let row = &probs[t * num_classes..(t + 1) * num_classes];
        let mut best_idx = 0usize;
        let mut best_prob = f32::NEG_INFINITY;
        for (c, &p) in row.iter().enumerate() {
            if p > best_prob {
                best_prob = p;
                best_idx = c;
            }
        }

        // Index 0 = CTC blank; collapse repeated consecutive tokens
        if best_idx != 0 && best_idx != prev_idx {
            if best_idx <= vocab.len() {
                out.push_str(&vocab[best_idx - 1]);
                conf_sum += best_prob;
                conf_count += 1;
            } else if best_idx == vocab.len() + 1 {
                out.push(' ');
                conf_sum += best_prob;
                conf_count += 1;
            }
        }
        prev_idx = best_idx;
    }

    let avg_conf = if conf_count > 0 {
        conf_sum / conf_count as f32
    } else {
        0.0
    };
    (out.trim().to_string(), avg_conf)
}
