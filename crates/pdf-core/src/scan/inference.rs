use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use image::{GenericImageView, RgbImage};
use tract_onnx::prelude::*;

use crate::geometry::RectPt;
use crate::{PdfCoreError, Result};

use super::detection::{postprocess_dbnet_heatmap, prepare_dbnet_input};
use super::recognition::{decode_ctc_greedy, prepare_crnn_input, REC_HEIGHT};

#[derive(Debug, Clone)]
pub struct OcrBoxResult {
    pub pixel_rect: RectPt,
    pub text: String,
    pub confidence: f32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OcrPageTimings {
    pub detect_ms: u64,
    pub recognize_ms: u64,
}

pub trait OcrBackend: Send + Sync {
    fn detect_and_recognize(&self, image: &RgbImage) -> Result<(Vec<OcrBoxResult>, OcrPageTimings)>;
    fn recognize_line_crop(&self, crop: &RgbImage) -> Result<(String, f32)>;
}

type CompiledPlan = TypedRunnableModel;

pub struct TractPaddleOcr {
    det_path: PathBuf,
    rec_path: PathBuf,
    vocab: Vec<String>,
    det_plans: Mutex<HashMap<(usize, usize), Arc<CompiledPlan>>>,
    rec_plans: Mutex<HashMap<usize, Arc<CompiledPlan>>>,
}

impl TractPaddleOcr {
    pub fn from_model_dir(models_dir: &Path) -> Result<Self> {
        let det_path = models_dir.join("ch_PP-OCRv4_det_infer.onnx");
        let rec_path = models_dir.join("ch_PP-OCRv4_rec_infer.onnx");
        let keys_path = models_dir.join("ppocr_keys_v1.txt");

        if !det_path.exists() || !rec_path.exists() || !keys_path.exists() {
            return Err(PdfCoreError::Scan(format!(
                "Missing offline PP-OCRv4 model assets in {}",
                models_dir.display()
            )));
        }

        let keys_raw = fs::read_to_string(&keys_path)
            .map_err(|e| PdfCoreError::Scan(format!("Failed reading {}: {e}", keys_path.display())))?;
        let vocab: Vec<String> = keys_raw
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect();

        Ok(Self {
            det_path,
            rec_path,
            vocab,
            det_plans: Mutex::new(HashMap::new()),
            rec_plans: Mutex::new(HashMap::new()),
        })
    }

    fn get_det_plan(&self, h: usize, w: usize) -> Result<Arc<CompiledPlan>> {
        if let Some(cached) = self.det_plans.lock().unwrap().get(&(h, w)).cloned() {
            return Ok(cached);
        }
        let mut model = tract_onnx::onnx()
            .model_for_path(&self.det_path)
            .map_err(|e| PdfCoreError::Scan(format!("tract det load failed: {e}")))?;
        model
            .set_input_fact(0, InferenceFact::dt_shape(f32::datum_type(), tvec!(1, 3, h, w)))
            .map_err(|e| PdfCoreError::Scan(format!("tract det input shape failed: {e}")))?;
        let arc = model
            .into_optimized()
            .map_err(|e| PdfCoreError::Scan(format!("tract det optimize failed: {e}")))?
            .into_runnable()
            .map_err(|e| PdfCoreError::Scan(format!("tract det runnable failed: {e}")))?;
        self.det_plans.lock().unwrap().insert((h, w), arc.clone());
        Ok(arc)
    }

    fn get_rec_plan(&self, bucket_w: usize) -> Result<Arc<CompiledPlan>> {
        if let Some(cached) = self.rec_plans.lock().unwrap().get(&bucket_w).cloned() {
            return Ok(cached);
        }
        let mut model = tract_onnx::onnx()
            .model_for_path(&self.rec_path)
            .map_err(|e| PdfCoreError::Scan(format!("tract rec load failed: {e}")))?;
        model
            .set_input_fact(
                0,
                InferenceFact::dt_shape(f32::datum_type(), tvec!(1, 3, REC_HEIGHT, bucket_w)),
            )
            .map_err(|e| PdfCoreError::Scan(format!("tract rec input shape failed: {e}")))?;
        let arc = model
            .into_optimized()
            .map_err(|e| PdfCoreError::Scan(format!("tract rec optimize failed: {e}")))?
            .into_runnable()
            .map_err(|e| PdfCoreError::Scan(format!("tract rec runnable failed: {e}")))?;
        self.rec_plans.lock().unwrap().insert(bucket_w, arc.clone());
        Ok(arc)
    }
}

impl OcrBackend for TractPaddleOcr {
    fn detect_and_recognize(&self, image: &RgbImage) -> Result<(Vec<OcrBoxResult>, OcrPageTimings)> {
        let t_det = Instant::now();
        let (det_tensor, det_w, det_h) = prepare_dbnet_input(image, 960);
        let det_plan = self.get_det_plan(det_h, det_w)?;
        let det_outputs = det_plan
            .run(tvec!(det_tensor.into()))
            .map_err(|e| PdfCoreError::Scan(format!("tract det execution failed: {e}")))?;
        let det_plain = det_outputs[0]
            .try_as_plain_ram()
            .map_err(|e| PdfCoreError::Scan(format!("tract det plain ram failed: {e}")))?;
        let prob_slice = det_plain
            .as_slice::<f32>()
            .map_err(|e| PdfCoreError::Scan(format!("tract det tensor slice failed: {e}")))?;
        let boxes = postprocess_dbnet_heatmap(prob_slice, det_w, det_h, image.width(), image.height());
        let detect_ms = t_det.elapsed().as_millis() as u64;

        let t_rec = Instant::now();
        let mut results = Vec::new();
        for rect in boxes {
            let x0 = (rect.x0.floor() as u32).min(image.width().saturating_sub(1));
            let y0 = (rect.y0.floor() as u32).min(image.height().saturating_sub(1));
            let x1 = (rect.x1.ceil() as u32).clamp(x0 + 1, image.width());
            let y1 = (rect.y1.ceil() as u32).clamp(y0 + 1, image.height());
            let crop = image.view(x0, y0, x1 - x0, y1 - y0).to_image();
            let (text, conf) = self.recognize_line_crop(&crop)?;
            if !text.is_empty() && conf >= 0.35 {
                results.push(OcrBoxResult {
                    pixel_rect: rect,
                    text,
                    confidence: conf,
                });
            }
        }
        let recognize_ms = t_rec.elapsed().as_millis() as u64;

        Ok((
            results,
            OcrPageTimings {
                detect_ms,
                recognize_ms,
            },
        ))
    }

    fn recognize_line_crop(&self, crop: &RgbImage) -> Result<(String, f32)> {
        let (rec_tensor, bucket_w) = prepare_crnn_input(crop);
        let rec_plan = self.get_rec_plan(bucket_w)?;
        let rec_outputs = rec_plan
            .run(tvec!(rec_tensor.into()))
            .map_err(|e| PdfCoreError::Scan(format!("tract rec execution failed: {e}")))?;
        let shape = rec_outputs[0].shape();
        if shape.len() != 3 {
            return Err(PdfCoreError::Scan(format!("Unexpected rec output shape: {shape:?}")));
        }
        let time_steps = shape[1];
        let num_classes = shape[2];
        let rec_plain = rec_outputs[0]
            .try_as_plain_ram()
            .map_err(|e| PdfCoreError::Scan(format!("tract rec plain ram failed: {e}")))?;
        let probs = rec_plain
            .as_slice::<f32>()
            .map_err(|e| PdfCoreError::Scan(format!("tract rec tensor slice failed: {e}")))?;
        Ok(decode_ctc_greedy(probs, time_steps, num_classes, &self.vocab))
    }
}
