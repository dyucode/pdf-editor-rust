use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use eframe::egui;
use lopdf::Document;
use pdf_core::content::interpreter::{extract_page_box_spec, interpret_page};
use pdf_core::content::xobjects::resolve_page_object_id;
use pdf_core::document::{
    BlockContent, BlockEngineKind, BlockId, DocumentId, DocumentSession, EditCapability,
    EditableBlock, RevisionId, RichSpan, ScanRepairParams, SourceAnchor, TextAlignment,
};
use pdf_core::export::materialize_revision_for_page;
use pdf_core::geometry::{PageViewportTransform, ParagraphGeometry, RectPt, ScreenPoint};
use pdf_core::rendering::{PageRenderer, RgbaBitmap, TileCoord};
use pdf_core::scan::{
    fit_scanned_font_and_optics, sample_deep_ink_and_paper, OcrBackend, TractPaddleOcr,
};
use pdf_core::typography::FontCatalog;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobPriority {
    P0ActiveEditCleanSurface = 0,
    P1VisiblePageRender = 1,
    P2PageOcrAndAnalysis = 2,
    P3NeighborPrefetch = 3,
    P4Thumbnail = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobKind {
    CleanEditingSurface {
        block_id: BlockId,
        dpi_milli: u32,
        scan_params_hash: u64,
    },
    FullPageRender { dpi_milli: u32, original: bool },
    ThumbnailRender { dpi_milli: u32 },
    TileRender { coord: TileCoord },
    PageOcr,
    PageGlyphAtlas { atlas_gen: u64 },
    RegionOcr {
        region_hash: u64,
        session_token: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobKey {
    pub doc_id: DocumentId,
    pub revision: RevisionId,
    pub page_index: u32,
    pub generation: u64,
    pub kind: JobKind,
}

pub enum WorkerRequest {
    CleanEditingSurface {
        session: DocumentSession,
        block_id: BlockId,
        dpi: f32,
        scan_params_override: Option<ScanRepairParams>,
    },
    FullPageRender {
        session: DocumentSession,
        dpi: f32,
        original: bool,
    },
    TileRender {
        session: DocumentSession,
        coord: TileCoord,
        tile_size_px: u32,
    },
    PageOcr {
        session: DocumentSession,
    },
    PageGlyphAtlas {
        session: DocumentSession,
        atlas_gen: u64,
    },
    RegionOcr {
        session: DocumentSession,
        region_page_rect: RectPt,
        erase_only: bool,
        session_token: u64,
    },
}

pub struct ScheduledJob {
    pub priority: JobPriority,
    pub key: JobKey,
    pub request: WorkerRequest,
}

pub enum WorkerResultPayload {
    Bitmap(RgbaBitmap),
    OcrBlocks(Vec<EditableBlock>),
    OcrUnavailable(String),
    OcrFailed(String),
    PageGlyphAtlas {
        atlas_gen: u64,
        atlas: pdf_core::scan::PageGlyphAtlas,
    },
    RegionErase {
        block: EditableBlock,
    },
    RegionRecognized {
        block: EditableBlock,
        session_token: u64,
    },
    RegionOcrFailed(String),
    Error(String),
}

pub struct CompletedJob {
    pub key: JobKey,
    pub payload: WorkerResultPayload,
}

#[derive(Debug, Clone, Copy)]
pub struct ActiveViewIdentity {
    pub doc_id: DocumentId,
    pub revision: RevisionId,
    pub min_generation: u64,
}

pub fn is_job_result_fresh(key: &JobKey, active: &ActiveViewIdentity) -> bool {
    // M10: User-requested `RegionOcr` (including marquee erase) and `PageGlyphAtlas` are
    // document-scoped so intervening edits or consecutive erases never silently drop them!
    if matches!(
        key.kind,
        JobKind::PageGlyphAtlas { .. } | JobKind::RegionOcr { .. }
    ) {
        return key.doc_id == active.doc_id && key.generation >= active.min_generation;
    }
    key.doc_id == active.doc_id
        && key.revision == active.revision
        && key.generation >= active.min_generation
}

/// Estimates physical font size (in 0.5-pt increments) from individual detected OCR line heights
/// rather than the full multiline selection box height (fixes R2-M7).
pub fn estimate_ocr_font_size_pt(
    region_height_pt: f64,
    detected_line_heights_pt: &[f64],
) -> f64 {
    let mut valid: Vec<f64> = detected_line_heights_pt
        .iter()
        .copied()
        .filter(|h| h.is_finite() && *h >= 4.0)
        .collect();
    let base_line_h = if !valid.is_empty() {
        valid.sort_by(f64::total_cmp);
        valid[valid.len() / 2]
    } else {
        region_height_pt.max(6.0)
    };
    let raw = (base_line_h * 0.78).clamp(7.5, 42.0);
    (raw * 2.0).round() * 0.5
}

fn measure_trimmed_ink_height_px(crop: &image::RgbImage, paper_luma: f32) -> Option<f64> {
    let (w, h) = (crop.width() as usize, crop.height() as usize);
    if w < 4 || h < 4 {
        return None;
    }
    let min_hits = (w / 24).clamp(2, 8);
    let mut first_row = None;
    let mut last_row = None;
    for y in 0..h {
        let mut hits = 0usize;
        for x in 0..w {
            let p = crop.get_pixel(x as u32, y as u32).0;
            let luma = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
            if (luma - paper_luma).abs() > 24.0 {
                hits += 1;
                if hits >= min_hits {
                    break;
                }
            }
        }
        if hits >= min_hits {
            if first_row.is_none() {
                first_row = Some(y);
            }
            last_row = Some(y);
        }
    }
    match (first_row, last_row) {
        (Some(y0), Some(y1)) if y1 >= y0 + 3 => Some((y1 - y0 + 1) as f64),
        _ => None,
    }
}

const QUEUE_CAPS: [usize; 5] = [4, 16, 8, 12, 32];

struct SharedQueues {
    lanes: [VecDeque<ScheduledJob>; 5],
    shutdown: bool,
}

impl Default for SharedQueues {
    fn default() -> Self {
        Self {
            lanes: [
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
            ],
            shutdown: false,
        }
    }
}

pub struct PriorityScheduler {
    shared: Arc<(Mutex<SharedQueues>, Condvar)>,
    shutdown_flag: Arc<AtomicBool>,
    rx: Receiver<CompletedJob>,
    workers: Vec<JoinHandle<()>>,
}

impl PriorityScheduler {
    pub fn spawn(
        egui_ctx: Option<egui::Context>,
        models_dir: Option<PathBuf>,
        extra_fonts_dir: Option<PathBuf>,
    ) -> Self {
        let shared = Arc::new((Mutex::new(SharedQueues::default()), Condvar::new()));
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();

        // Spawn 2 priority workers: worker 0 prioritizes interactive rendering (`P0/P1`),
        // worker 1 handles full P0..P4 including pure-Rust offline OCR without blocking P0!
        let mut workers = Vec::with_capacity(2);
        for worker_idx in 0..2 {
            let shared_cl = shared.clone();
            let shutdown_cl = shutdown_flag.clone();
            let tx_cl = tx.clone();
            let ctx_cl = egui_ctx.clone();
            let models_cl = models_dir.clone();
            let fonts_cl = extra_fonts_dir.clone();
            let allow_ocr = worker_idx == 1;
            let handle = thread::Builder::new()
                .name(format!("pdf-worker-{worker_idx}"))
                .spawn(move || {
                    worker_loop(
                        shared_cl,
                        shutdown_cl,
                        tx_cl,
                        ctx_cl,
                        models_cl,
                        fonts_cl,
                        allow_ocr,
                    );
                })
                .expect("spawn pdf-worker thread");
            workers.push(handle);
        }

        Self {
            shared,
            shutdown_flag,
            rx,
            workers,
        }
    }

    /// Enqueues `job` and returns any evicted/superseded `JobKey`s so the caller can clear `requested_*` tracking sets (fixes M11).
    pub fn enqueue(&self, job: ScheduledJob) -> Vec<JobKey> {
        let lane_idx = job.priority as usize;
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().unwrap();
        let lane = &mut guard.lanes[lane_idx];
        let mut evicted = Vec::new();

        // Coalesce identical job keys or superseded clean-surface / full-page renders
        let mut i = 0;
        while i < lane.len() {
            let same_slot = lane[i].key.doc_id == job.key.doc_id
                && lane[i].key.page_index == job.key.page_index
                && lane[i].key.kind == job.key.kind;
            if same_slot {
                let removed = lane.remove(i).unwrap();
                if removed.key != job.key {
                    evicted.push(removed.key);
                }
            } else {
                i += 1;
            }
        }

        while lane.len() >= QUEUE_CAPS[lane_idx] {
            if let Some(old) = lane.pop_front() {
                evicted.push(old.key);
            }
        }
        lane.push_back(job);
        cv.notify_all();
        evicted
    }

    pub fn prune_stale(&self, active: ActiveViewIdentity) -> Vec<JobKey> {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap();
        let mut pruned = Vec::new();
        for lane in &mut guard.lanes {
            let mut i = 0;
            while i < lane.len() {
                if !is_job_result_fresh(&lane[i].key, &active) {
                    pruned.push(lane.remove(i).unwrap().key);
                } else {
                    i += 1;
                }
            }
        }
        pruned
    }

    pub fn drain_results(&self, active: ActiveViewIdentity) -> (Vec<CompletedJob>, Vec<JobKey>) {
        let mut fresh = Vec::new();
        let mut stale_keys = Vec::new();
        while let Ok(done) = self.rx.try_recv() {
            if is_job_result_fresh(&done.key, &active) {
                fresh.push(done);
            } else {
                stale_keys.push(done.key);
            }
        }
        (fresh, stale_keys)
    }
}

impl Drop for PriorityScheduler {
    fn drop(&mut self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        {
            let (lock, cv) = &*self.shared;
            let mut guard = lock.lock().unwrap();
            guard.shutdown = true;
            for lane in &mut guard.lanes {
                lane.clear();
            }
            cv.notify_all();
        }
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

fn pop_next_job(queues: &mut SharedQueues, allow_ocr: bool) -> Option<ScheduledJob> {
    for lane in &mut queues.lanes {
        if let Some(pos) = lane.iter().position(|j| {
            allow_ocr || !matches!(j.key.kind, JobKind::PageOcr | JobKind::RegionOcr { .. })
        }) {
            return lane.remove(pos);
        }
    }
    None
}

fn worker_loop(
    shared: Arc<(Mutex<SharedQueues>, Condvar)>,
    shutdown_flag: Arc<AtomicBool>,
    tx: Sender<CompletedJob>,
    egui_ctx: Option<egui::Context>,
    models_dir: Option<PathBuf>,
    extra_fonts_dir: Option<PathBuf>,
    allow_ocr: bool,
) {
    let mut catalog = FontCatalog::load_essential_system_fonts(extra_fonts_dir.as_deref());
    let mut ocr_engine: Option<TractPaddleOcr> = None;
    let mut ocr_error: Option<String> = None;
    let mut ocr_attempted = false;

    loop {
        let job = {
            let (lock, cv) = &*shared;
            let mut guard = lock.lock().unwrap();
            loop {
                if guard.shutdown || shutdown_flag.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(j) = pop_next_job(&mut guard, allow_ocr) {
                    break j;
                }
                guard = cv.wait(guard).unwrap();
            }
        };

        let payload = execute_job(
            &job,
            &mut catalog,
            &mut ocr_engine,
            &mut ocr_error,
            &mut ocr_attempted,
            models_dir.as_deref(),
            &shutdown_flag,
        );

        let _ = tx.send(CompletedJob {
            key: job.key,
            payload,
        });
        if let Some(ctx) = &egui_ctx {
            ctx.request_repaint();
        }
    }
}

fn effective_pdf_bytes_for_page(
    session: &DocumentSession,
    rev: RevisionId,
    page_index: u32,
    catalog: &mut FontCatalog,
) -> pdf_core::Result<Vec<u8>> {
    if session
        .resolved_dirty_blocks_at_revision(rev, page_index)
        .is_empty()
    {
        Ok(session.source_bytes.to_vec())
    } else {
        materialize_revision_for_page(session, rev, catalog, None, Some(page_index))
    }
}

fn page_dimensions_from_bytes(pdf_bytes: &[u8], page_index: u32) -> (f64, f64) {
    if let Ok(doc) = Document::load_mem(pdf_bytes) {
        if let Ok(pid) = resolve_page_object_id(&doc, page_index) {
            let spec = extract_page_box_spec(&doc, pid);
            let vp = PageViewportTransform {
                spec,
                page_origin_screen: ScreenPoint::new(0.0, 0.0),
                zoom: 1.0,
                pixels_per_point: 1.0,
            };
            return vp.page_dimensions_pt();
        }
    }
    (595.0, 842.0)
}

fn execute_job(
    job: &ScheduledJob,
    catalog: &mut FontCatalog,
    ocr_engine: &mut Option<TractPaddleOcr>,
    ocr_error: &mut Option<String>,
    ocr_attempted: &mut bool,
    models_dir: Option<&std::path::Path>,
    shutdown_flag: &AtomicBool,
) -> WorkerResultPayload {
    let key = job.key;
    match &job.request {
        WorkerRequest::CleanEditingSurface {
            session,
            block_id,
            dpi,
            scan_params_override,
        } => {
            // For scanned image blocks, materialize page-local temporary deletion of `block_id`
            // (honoring live `scan_params_override` — fixes M2 & M13!)
            let is_scan = session
                .block_at_revision(key.revision, *block_id)
                .is_some_and(|b| b.engine == BlockEngineKind::ScannedImage);
            let res = if is_scan {
                let mut temp = session.clone();
                temp.delete_block_with_scan_params(*block_id, *scan_params_override);
                let rev = temp.current_revision();
                materialize_revision_for_page(&temp, rev, catalog, None, Some(key.page_index))
                    .and_then(|bytes| PageRenderer::render_full_page_pdf_bytes(&bytes, key.page_index, *dpi))
            } else {
                PageRenderer::render_clean_editing_surface(
                    session,
                    key.revision,
                    key.page_index,
                    *block_id,
                    *dpi,
                    catalog,
                )
            };
            match res {
                Ok(bmp) => WorkerResultPayload::Bitmap(bmp),
                Err(e) => WorkerResultPayload::Error(e.to_string()),
            }
        }
        WorkerRequest::FullPageRender {
            session,
            dpi,
            original,
        } => {
            let bytes_res = if *original {
                Ok(session.source_bytes.to_vec())
            } else {
                effective_pdf_bytes_for_page(session, key.revision, key.page_index, catalog)
            };
            match bytes_res.and_then(|b| PageRenderer::render_full_page_pdf_bytes(&b, key.page_index, *dpi)) {
                Ok(bmp) => WorkerResultPayload::Bitmap(bmp),
                Err(e) => WorkerResultPayload::Error(e.to_string()),
            }
        }
        WorkerRequest::TileRender {
            session,
            coord,
            tile_size_px,
        } => {
            let bytes_res =
                effective_pdf_bytes_for_page(session, key.revision, key.page_index, catalog);
            match bytes_res.and_then(|b| {
                PageRenderer::render_tile_pdf_bytes(&b, key.page_index, *coord, *tile_size_px)
            }) {
                Ok(bmp) => WorkerResultPayload::Bitmap(bmp),
                Err(e) => WorkerResultPayload::Error(e.to_string()),
            }
        }
        WorkerRequest::PageGlyphAtlas { session, atlas_gen } => {
            let atlas_blocks = session.atlas_source_blocks(key.page_index);
            match pdf_core::scan::extract_canonical_page_glyph_atlas_from_pdf(
                &session.source_bytes,
                key.page_index,
                &atlas_blocks,
                *atlas_gen,
            ) {
                Ok(atlas) => WorkerResultPayload::PageGlyphAtlas {
                    atlas_gen: *atlas_gen,
                    atlas,
                },
                Err(e) => WorkerResultPayload::Error(format!("提取同页真字图集失败: {e}")),
            }
        }
        WorkerRequest::PageOcr { session } => {
            if shutdown_flag.load(Ordering::SeqCst) {
                return WorkerResultPayload::OcrFailed("后台任务已取消".into());
            }
            ensure_ocr_loaded(ocr_engine, ocr_error, ocr_attempted, models_dir);
            let Some(ocr) = ocr_engine.as_ref() else {
                let reason = ocr_error
                    .clone()
                    .unwrap_or_else(|| "未找到 assets/models 离线 PP-OCRv4 模型".to_string());
                return WorkerResultPayload::OcrUnavailable(reason);
            };
            if shutdown_flag.load(Ordering::SeqCst) {
                return WorkerResultPayload::OcrFailed("后台任务已取消".into());
            }
            let bmp = match PageRenderer::render_full_page_pdf_bytes(
                &session.source_bytes,
                key.page_index,
                180.0,
            ) {
                Ok(b) => b,
                Err(e) => {
                    return WorkerResultPayload::OcrFailed(format!("渲染待识别扫描页失败：{e}"));
                }
            };
            if shutdown_flag.load(Ordering::SeqCst) {
                return WorkerResultPayload::OcrFailed("后台任务已取消".into());
            }
            let rgb = bmp.to_rgb_image();
            let (pw_pt, ph_pt) = page_dimensions_from_bytes(&session.source_bytes, key.page_index);
            let sx = pw_pt / rgb.width().max(1) as f64;
            let sy = ph_pt / rgb.height().max(1) as f64;

            // Collect any hidden Tr=3 glyphs on this page so scan blocks pair & clean them on edit
            let hidden_glyphs = Document::load_mem(&session.source_bytes)
                .ok()
                .and_then(|doc| interpret_page(&doc, key.page_index).ok())
                .map(|ip| {
                    ip.glyphs
                        .into_iter()
                        .filter(|g| g.is_invisible_ocr())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            let (boxes, _) = match ocr.detect_and_recognize(&rgb) {
                Ok(r) => r,
                Err(e) => {
                    return WorkerResultPayload::OcrFailed(format!("离线 OCR 推理失败：{e}"));
                }
            };

            let mut out_blocks = Vec::with_capacity(boxes.len());
            for (idx, ob) in boxes.into_iter().enumerate() {
                // N5: Cooperative shutdown check inside per-box font fitting loop!
                if shutdown_flag.load(Ordering::SeqCst) {
                    return WorkerResultPayload::OcrFailed("后台任务已取消".into());
                }
                let rect_pt = RectPt::new(
                    ob.pixel_rect.x0 * sx,
                    ob.pixel_rect.y0 * sy,
                    ob.pixel_rect.x1 * sx,
                    ob.pixel_rect.y1 * sy,
                );
                if rect_pt.width() < 6.0 || rect_pt.height() < 5.0 {
                    continue;
                }

                // Avoid duplicating native visible vector blocks that already cover this exact region
                let overlaps_native = session
                    .blocks_at_revision(key.revision, key.page_index)
                    .into_iter()
                    .any(|b| {
                        b.engine == BlockEngineKind::NativeVector
                            && b.geometry.page_bounds().intersects(&rect_pt)
                    });
                if overlaps_native {
                    continue;
                }

                let ix0 = (ob.pixel_rect.x0.floor().max(0.0) as u32).min(rgb.width() - 1);
                let iy0 = (ob.pixel_rect.y0.floor().max(0.0) as u32).min(rgb.height() - 1);
                let ix1 = (ob.pixel_rect.x1.ceil() as u32).clamp(ix0 + 1, rgb.width());
                let iy1 = (ob.pixel_rect.y1.ceil() as u32).clamp(iy0 + 1, rgb.height());
                let crop = image::GenericImageView::view(&rgb, ix0, iy0, ix1 - ix0, iy1 - iy0).to_image();
                let sample = sample_deep_ink_and_paper(&crop);

                let paired_hidden: Vec<u64> = hidden_glyphs
                    .iter()
                    .filter(|g| g.page_quad.bounding_rect().intersects(&rect_pt))
                    .map(|g| g.glyph_uid)
                    .collect();

                let paper_luma = 0.299 * sample.paper_color.r as f32
                    + 0.587 * sample.paper_color.g as f32
                    + 0.114 * sample.paper_color.b as f32;
                let trimmed_h_pt = measure_trimmed_ink_height_px(&crop, paper_luma)
                    .map(|px| px * sy)
                    .unwrap_or_else(|| rect_pt.height());
                let est_fs = estimate_ocr_font_size_pt(rect_pt.height(), &[trimmed_h_pt]);
                let fit = fit_scanned_font_and_optics(catalog, &crop, &ob.text, &sample);
                let geom = ParagraphGeometry::from_page_rect(rect_pt);
                let content = BlockContent::Text {
                    spans: vec![RichSpan {
                        text: ob.text,
                        font_family: fit.font_family,
                        font_size_pt: est_fs,
                        color: sample.ink_color,
                        bold: fit.bold,
                        italic: fit.italic,
                    }],
                    line_height_factor: 1.28,
                    alignment: TextAlignment::Left,
                    auto_shrink: false,
                };
                out_blocks.push(EditableBlock {
                    id: BlockId(10_000 + idx as u64),
                    engine: BlockEngineKind::ScannedImage,
                    capability: EditCapability::ScanEditable,
                    source: SourceAnchor::ScanRegion {
                        page_index: key.page_index,
                        original_bounds: rect_pt,
                        hidden_ocr_glyph_ids: paired_hidden,
                        ocr_confidence: ob.confidence,
                    },
                    original_content: content.clone(),
                    original_geometry: geom,
                    current: content,
                    geometry: geom,
                    scan_params: ScanRepairParams {
                        scan_realism: fit.scan_realism,
                        stroke_weight_delta: fit.stroke_weight_delta,
                        horiz_scale_pct: fit.horiz_scale_pct,
                        ..Default::default()
                    },
                    synthesized_patch: None,
                    z_order: 100 + idx as u64,
                    dirty: false,
                    version: 0,
                });
            }

            WorkerResultPayload::OcrBlocks(out_blocks)
        }
        WorkerRequest::RegionOcr {
            session,
            region_page_rect,
            erase_only,
            session_token,
        } => {
            let (pw_pt, ph_pt) = page_dimensions_from_bytes(&session.source_bytes, key.page_index);
            let page_domain = RectPt::new(0.0, 0.0, pw_pt.max(1.0), ph_pt.max(1.0));
            let Some(clipped_rect) = region_page_rect.intersection(&page_domain) else {
                return WorkerResultPayload::RegionOcrFailed("框选区域超出页面范围，未修改原文档".into());
            };
            if clipped_rect.width() < 6.0 || clipped_rect.height() < 5.0 {
                return WorkerResultPayload::RegionOcrFailed("框选区域过小，请重新框选目标区域".into());
            }

            ensure_ocr_loaded(ocr_engine, ocr_error, ocr_attempted, models_dir);
            if !*erase_only && ocr_engine.is_none() {
                let reason = ocr_error
                    .clone()
                    .unwrap_or_else(|| "离线 OCR 模型不可用".to_string());
                return WorkerResultPayload::RegionOcrFailed(format!(
                    "无法识别选区文字（{reason}），原页面未做任何修改；如需无痕擦除请切换为「直接擦除」模式"
                ));
            }

            let Ok(bmp) = PageRenderer::render_full_page_pdf_bytes(
                &session.source_bytes,
                key.page_index,
                200.0,
            ) else {
                return WorkerResultPayload::Error("无法渲染当前页面用于区域修复".into());
            };
            let rgb = bmp.to_rgb_image();
            let sx = rgb.width() as f64 / pw_pt.max(1.0);
            let sy = rgb.height() as f64 / ph_pt.max(1.0);

            let paired_hidden: Vec<u64> = Document::load_mem(&session.source_bytes)
                .ok()
                .and_then(|doc| interpret_page(&doc, key.page_index).ok())
                .map(|ip| {
                    ip.glyphs
                        .into_iter()
                        .filter(|g| {
                            g.is_invisible_ocr()
                                && g.page_quad.bounding_rect().intersects(&clipped_rect)
                        })
                        .map(|g| g.glyph_uid)
                        .collect()
                })
                .unwrap_or_default();

            let ix0 = ((clipped_rect.x0 * sx).floor().max(0.0) as u32).min(rgb.width() - 1);
            let iy0 = ((clipped_rect.y0 * sy).floor().max(0.0) as u32).min(rgb.height() - 1);
            let ix1 = ((clipped_rect.x1 * sx).ceil().max((ix0 + 1) as f64) as u32).min(rgb.width());
            let iy1 = ((clipped_rect.y1 * sy).ceil().max((iy0 + 1) as f64) as u32).min(rgb.height());
            let crop = image::GenericImageView::view(&rgb, ix0, iy0, ix1 - ix0, iy1 - iy0).to_image();
            let sample = sample_deep_ink_and_paper(&crop);

            let geom = ParagraphGeometry::from_page_rect(clipped_rect);
            if *erase_only {
                let blk = EditableBlock {
                    id: BlockId(0),
                    engine: BlockEngineKind::ScannedImage,
                    capability: EditCapability::ScanEditable,
                    source: SourceAnchor::ScanRegion {
                        page_index: key.page_index,
                        original_bounds: clipped_rect,
                        hidden_ocr_glyph_ids: paired_hidden,
                        ocr_confidence: 1.0,
                    },
                    original_content: BlockContent::Deleted,
                    original_geometry: geom,
                    current: BlockContent::Deleted,
                    geometry: geom,
                    scan_params: ScanRepairParams::default(),
                    synthesized_patch: None,
                    z_order: 0,
                    dirty: true,
                    version: 1,
                };
                return WorkerResultPayload::RegionErase { block: blk };
            }

            // R2-B5 & R2-M7: Only explicit `erase_only` may erase without recognized text,
            // and multiline selections estimate font size from individual detected line boxes!
            let ocr = ocr_engine.as_ref().unwrap();
            let mut detected_line_heights_pt: Vec<f64> = Vec::new();
            let mut best_single_line_fit: Option<(image::RgbImage, String)> = None;
            let ocr_outcome = if crop.height() > 42 {
                match ocr.detect_and_recognize(&crop) {
                    Ok((lines, _)) if !lines.is_empty() => {
                        let avg_c =
                            lines.iter().map(|l| l.confidence).sum::<f32>() / lines.len() as f32;
                        for l in &lines {
                            detected_line_heights_pt.push(l.pixel_rect.height() / sy.max(1e-4));
                        }
                        // M7: Fit font & optics on a matching single-line crop+text pair rather than
                        // comparing 1 line of text against a combined multiline area!
                        if let Some(best_line) = lines
                            .iter()
                            .filter(|l| !l.text.trim().is_empty())
                            .max_by(|a, b| {
                                a.confidence
                                    .partial_cmp(&b.confidence)
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            })
                        {
                            let lx0 = (best_line.pixel_rect.x0.floor().max(0.0) as u32)
                                .min(crop.width().saturating_sub(1));
                            let ly0 = (best_line.pixel_rect.y0.floor().max(0.0) as u32)
                                .min(crop.height().saturating_sub(1));
                            let lx1 = (best_line.pixel_rect.x1.ceil().max((lx0 + 1) as f64) as u32)
                                .min(crop.width());
                            let ly1 = (best_line.pixel_rect.y1.ceil().max((ly0 + 1) as f64) as u32)
                                .min(crop.height());
                            if lx1 > lx0 + 5 && ly1 > ly0 + 5 {
                                let sub = image::GenericImageView::view(
                                    &crop,
                                    lx0,
                                    ly0,
                                    lx1 - lx0,
                                    ly1 - ly0,
                                )
                                .to_image();
                                best_single_line_fit = Some((sub, best_line.text.clone()));
                            }
                        }
                        let joined = lines
                            .into_iter()
                            .map(|l| l.text)
                            .collect::<Vec<_>>()
                            .join("\n");
                        Ok((joined, avg_c))
                    }
                    _ => ocr.recognize_line_crop(&crop),
                }
            } else {
                ocr.recognize_line_crop(&crop)
            };

            let (recognized_text, conf) = match ocr_outcome {
                Ok((txt, c)) if !txt.trim().is_empty() => (txt, c),
                _ => {
                    return WorkerResultPayload::RegionOcrFailed(
                        "选区内未识别到可编辑文字，未修改原页面（如需擦除底纹请切换「直接擦除」模式）".into(),
                    );
                }
            };

            if detected_line_heights_pt.is_empty() {
                let line_cnt = recognized_text.lines().count().max(1) as f64;
                let paper_luma = 0.299 * sample.paper_color.r as f32
                    + 0.587 * sample.paper_color.g as f32
                    + 0.114 * sample.paper_color.b as f32;
                let single_h = if line_cnt > 1.0 {
                    clipped_rect.height() / line_cnt
                } else {
                    measure_trimmed_ink_height_px(&crop, paper_luma)
                        .map(|px| px / sy.max(1e-4))
                        .unwrap_or_else(|| clipped_rect.height())
                };
                detected_line_heights_pt.push(single_h);
            }
            let est_fs = estimate_ocr_font_size_pt(clipped_rect.height(), &detected_line_heights_pt);
            let fit = if let Some((ref line_img, ref line_txt)) = best_single_line_fit {
                let line_sample = sample_deep_ink_and_paper(line_img);
                fit_scanned_font_and_optics(catalog, line_img, line_txt, &line_sample)
            } else {
                fit_scanned_font_and_optics(catalog, &crop, &recognized_text, &sample)
            };
            let content = BlockContent::Text {
                spans: vec![RichSpan {
                    text: recognized_text,
                    font_family: fit.font_family,
                    font_size_pt: est_fs,
                    color: sample.ink_color,
                    bold: fit.bold,
                    italic: fit.italic,
                }],
                line_height_factor: 1.3,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            };

            let blk = EditableBlock {
                id: BlockId(0),
                engine: BlockEngineKind::ScannedImage,
                capability: EditCapability::ScanEditable,
                source: SourceAnchor::ScanRegion {
                    page_index: key.page_index,
                    original_bounds: clipped_rect,
                    hidden_ocr_glyph_ids: paired_hidden,
                    ocr_confidence: conf,
                },
                original_content: content.clone(),
                original_geometry: geom,
                current: content,
                geometry: geom,
                scan_params: ScanRepairParams {
                    scan_realism: fit.scan_realism,
                    stroke_weight_delta: fit.stroke_weight_delta,
                    horiz_scale_pct: fit.horiz_scale_pct,
                    ..Default::default()
                },
                synthesized_patch: None,
                z_order: 0,
                dirty: false,
                version: 0,
            };
            WorkerResultPayload::RegionRecognized {
                block: blk,
                session_token: *session_token,
            }
        }
    }
}

fn ensure_ocr_loaded(
    ocr_engine: &mut Option<TractPaddleOcr>,
    ocr_error: &mut Option<String>,
    ocr_attempted: &mut bool,
    models_dir: Option<&std::path::Path>,
) {
    if *ocr_attempted {
        return;
    }
    *ocr_attempted = true;
    match models_dir {
        Some(dir) => match TractPaddleOcr::from_model_dir(dir) {
            Ok(engine) => *ocr_engine = Some(engine),
            Err(e) => *ocr_error = Some(e.to_string()),
        },
        None => {
            *ocr_error = Some("未检测到 assets/models 目录".to_string());
        }
    }
}
