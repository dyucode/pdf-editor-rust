use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use eframe::egui;
use lopdf::Document;
use pdf_core::content::interpreter::extract_page_box_spec;
use pdf_core::content::xobjects::resolve_page_object_id;
use pdf_core::content::LayoutGranularity;
use pdf_core::document::{BlockEngineKind, BlockId, DocumentId, DocumentSession, RevisionId};
use pdf_core::export::{
    pdf_has_digital_signature, FileFingerprint, SaveCoordinator, SaveOutcome,
};
use pdf_core::geometry::{PageBoxSpec, PageRotation, RectPt};
use pdf_core::rendering::{open_pdf_session, PageRenderer, RgbaBitmap};
use pdf_core::typography::FontCatalog;
use pdf_core::PdfCoreError;

use crate::canvas::{render_document_canvas, CanvasEvent, CanvasRenderContext, CanvasUiState};
use crate::commands::{poll_global_shortcuts, ActiveTool, AppShortcut};
use crate::paragraph_editor::ParagraphEditingSession;
use crate::platform::{
    load_user_preferences, resolve_app_assets, save_user_preferences, AppAssetPaths,
    UserPreferences,
};
use crate::samples::{generate_electronic_contract_sample, generate_scanned_agreement_sample};
use crate::scheduler::{
    ActiveViewIdentity, CompletedJob, JobKey, JobKind, JobPriority, PriorityScheduler,
    ScheduledJob, WorkerRequest, WorkerResultPayload,
};
use crate::theme::{apply_modern_theme, install_cjk_ui_fonts, ThemePreference, ThemeTokens};
use crate::viewport::ViewportState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    AllowImmediateClose,
    PromptUnsavedChanges,
    WaitInflightSave,
}

enum AsyncSaveMessage {
    Completed {
        doc_id: DocumentId,
        path: PathBuf,
        result: Result<SaveOutcome, String>,
        close_after: bool,
    },
}

struct PasswordModalState {
    display_name: String,
    path: Option<PathBuf>,
    raw_bytes: Vec<u8>,
    password_input: String,
    error_msg: Option<String>,
}

pub struct PdfEditorApp {
    pub assets: AppAssetPaths,
    pub prefs: UserPreferences,
    pub theme_pref: ThemePreference,
    pub tokens: ThemeTokens,
    pub active_tool: ActiveTool,
    pub granularity: LayoutGranularity,

    pub next_doc_num: u64,
    pub session: Option<DocumentSession>,
    pub document_title: String,
    pub current_file_path: Option<PathBuf>,
    pub file_baseline: Option<FileFingerprint>,
    pub has_digital_signature: bool,
    pub was_auto_unlocked: bool,
    pub page_count: u32,
    pub current_page: u32,
    pub page_specs: Vec<PageBoxSpec>,

    pub viewport: ViewportState,
    pub compare_toggle_latched: bool,
    pub editor: ParagraphEditingSession,
    pub canvas_state: CanvasUiState,
    pub catalog: FontCatalog,
    pub available_families: Vec<(String, String, bool)>,

    pub save_coordinator: Arc<SaveCoordinator>,
    save_tx: Sender<AsyncSaveMessage>,
    save_rx: Receiver<AsyncSaveMessage>,

    scheduler: Option<PriorityScheduler>,
    generation: u64,
    page_textures: HashMap<(u32, RevisionId, u32), egui::TextureHandle>,
    requested_page_renders: HashSet<(u32, RevisionId, u32)>,
    original_textures: HashMap<u32, egui::TextureHandle>,
    requested_originals: HashSet<u32>,
    thumbnail_textures: HashMap<(u32, RevisionId), egui::TextureHandle>,
    requested_thumbnails: HashSet<(u32, RevisionId)>,
    clean_surface_tex: Option<(BlockId, RevisionId, egui::TextureHandle)>,
    ocr_completed_pages: HashSet<u32>,
    ocr_inflight_pages: HashSet<u32>,

    status_banner: Option<String>,
    password_modal: Option<PasswordModalState>,
    show_close_modal: bool,
    show_signature_confirm_modal: Option<PathBuf>,
    allow_verified_close: bool,
}

impl PdfEditorApp {
    pub fn new_headless() -> Self {
        let assets = resolve_app_assets();
        let catalog = FontCatalog::load_essential_system_fonts(assets.fonts_dir.as_deref());
        let available_families = catalog.list_unique_families();
        let (save_tx, save_rx) = mpsc::channel();
        let prefs = UserPreferences::default();

        Self {
            assets,
            theme_pref: ThemePreference::System,
            tokens: ThemeTokens::dark(),
            prefs,
            active_tool: ActiveTool::Edit,
            granularity: LayoutGranularity::Paragraph,
            next_doc_num: 1,
            session: None,
            document_title: String::new(),
            current_file_path: None,
            file_baseline: None,
            has_digital_signature: false,
            was_auto_unlocked: false,
            page_count: 0,
            current_page: 0,
            page_specs: Vec::new(),
            viewport: ViewportState::default(),
            compare_toggle_latched: false,
            editor: ParagraphEditingSession::default(),
            canvas_state: CanvasUiState::default(),
            catalog,
            available_families,
            save_coordinator: Arc::new(SaveCoordinator::new()),
            save_tx,
            save_rx,
            scheduler: None,
            generation: 1,
            page_textures: HashMap::new(),
            requested_page_renders: HashSet::new(),
            original_textures: HashMap::new(),
            requested_originals: HashSet::new(),
            thumbnail_textures: HashMap::new(),
            requested_thumbnails: HashSet::new(),
            clean_surface_tex: None,
            ocr_completed_pages: HashSet::new(),
            ocr_inflight_pages: HashSet::new(),
            status_banner: None,
            password_modal: None,
            show_close_modal: false,
            show_signature_confirm_modal: None,
            allow_verified_close: false,
        }
    }

    pub fn new(cc: &eframe::CreationContext<'_>, startup_path: Option<PathBuf>) -> Self {
        install_cjk_ui_fonts(&cc.egui_ctx);
        let prefs = load_user_preferences();
        let theme_pref = prefs.theme_preference();
        let tokens = apply_modern_theme(&cc.egui_ctx, theme_pref);

        let mut app = Self::new_headless();
        app.prefs = prefs;
        app.theme_pref = theme_pref;
        app.tokens = tokens;
        app.scheduler = Some(PriorityScheduler::spawn(
            Some(cc.egui_ctx.clone()),
            app.assets.models_dir.clone(),
            app.assets.fonts_dir.clone(),
        ));

        if let Some(path) = startup_path {
            let _ = app.open_pdf_from_disk(&path);
        }
        app
    }

    pub fn open_pdf_from_disk(&mut self, path: &Path) -> Result<(), String> {
        let bytes = fs::read(path).map_err(|e| format!("无法读取文件 {}: {e}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("文档.pdf")
            .to_string();
        self.open_pdf_bytes(name, Some(path.to_path_buf()), bytes, None)
    }

    pub fn open_pdf_bytes(
        &mut self,
        display_name: String,
        path: Option<PathBuf>,
        bytes: Vec<u8>,
        password: Option<&str>,
    ) -> Result<(), String> {
        let doc_id = DocumentId(self.next_doc_num);
        self.next_doc_num += 1;

        match open_pdf_session(doc_id, bytes.clone(), password, self.granularity) {
            Ok((sess, pages, unlocked)) => {
                let parsed_doc = Document::load_mem(&sess.source_bytes).ok();
                let signed = parsed_doc
                    .as_ref()
                    .is_some_and(pdf_has_digital_signature);
                let specs = extract_all_page_specs(parsed_doc.as_ref(), pages);

                self.editor.cancel_draft();
                self.canvas_state = CanvasUiState::default();
                self.page_textures.clear();
                self.requested_page_renders.clear();
                self.original_textures.clear();
                self.requested_originals.clear();
                self.thumbnail_textures.clear();
                self.requested_thumbnails.clear();
                self.clean_surface_tex = None;
                self.ocr_completed_pages.clear();
                self.ocr_inflight_pages.clear();
                self.generation += 1;

                self.file_baseline = path.as_deref().and_then(FileFingerprint::from_path);
                if let Some(p) = &path {
                    self.prefs.record_opened_path(p);
                    save_user_preferences(&self.prefs);
                }

                self.document_title = display_name;
                self.current_file_path = path;
                self.has_digital_signature = signed;
                self.was_auto_unlocked = unlocked;
                self.page_count = pages;
                self.current_page = 0;
                self.page_specs = specs;
                self.viewport = ViewportState::default();
                self.compare_toggle_latched = false;
                self.session = Some(sess);
                self.password_modal = None;

                self.status_banner = if unlocked {
                    Some("已自动解除文档编辑限制密码，保存时将输出可自由编辑的标准 PDF".into())
                } else if signed {
                    Some("提示：此 PDF 含有数字签名，编辑并保存后原签名将失效".into())
                } else {
                    None
                };

                self.schedule_visible_page_jobs();
                Ok(())
            }
            Err(PdfCoreError::Encrypted(msg)) => {
                self.password_modal = Some(PasswordModalState {
                    display_name,
                    path,
                    raw_bytes: bytes,
                    password_input: String::new(),
                    error_msg: if password.is_some() {
                        Some("密码不正确或加密算法不受支持，请重试".into())
                    } else {
                        None
                    },
                });
                Err(msg)
            }
            Err(e) => {
                let msg = format!("打开 PDF 失败：{e}");
                self.status_banner = Some(msg.clone());
                Err(msg)
            }
        }
    }

    pub fn set_compare_original(&mut self, comparing: bool) {
        // Must preserve zoom, pan_offset, AND uncommitted active draft!
        self.viewport.comparing_original = comparing;
        if comparing {
            self.request_original_page_render(self.current_page);
        }
    }

    pub fn has_unsaved_changes(&self) -> bool {
        let Some(sess) = &self.session else {
            return false;
        };
        if sess.is_dirty() {
            return true;
        }
        if self.editor.is_active() {
            if let Some(bid) = self.editor.active_block {
                if let Some(blk) = sess.block(bid) {
                    if blk.current.plain_text() != self.editor.draft_plain_text()
                        || blk.geometry != self.editor.draft_geometry
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn evaluate_close_request(&mut self, simulated_inflight_save: bool) -> CloseDecision {
        if self.allow_verified_close {
            return CloseDecision::AllowImmediateClose;
        }
        if simulated_inflight_save || self.save_coordinator.has_inflight_saves() {
            return CloseDecision::WaitInflightSave;
        }
        if self.has_unsaved_changes() {
            self.show_close_modal = true;
            return CloseDecision::PromptUnsavedChanges;
        }
        CloseDecision::AllowImmediateClose
    }

    fn active_view_identity(&self) -> Option<ActiveViewIdentity> {
        let sess = self.session.as_ref()?;
        Some(ActiveViewIdentity {
            doc_id: sess.doc_id,
            revision: sess.current_revision(),
            min_generation: self.generation,
        })
    }

    fn current_dpi_bucket(&self, ppp: f32) -> u32 {
        let raw_dpi = (72.0 * self.viewport.zoom * ppp as f64).clamp(72.0, 288.0);
        // Quantize to 24-DPI steps so smooth zoom reuses crisp cached textures without thrashing
        let stepped = ((raw_dpi / 24.0).round() * 24.0) as u32;
        stepped.clamp(72, 288) * 1000
    }

    fn schedule_visible_page_jobs(&mut self) {
        let (Some(sess), Some(sched)) = (&self.session, &self.scheduler) else {
            return;
        };
        let rev = sess.current_revision();
        let page = self.current_page;
        let dpi_milli = self.current_dpi_bucket(1.25);

        if self.requested_page_renders.insert((page, rev, dpi_milli)) {
            sched.enqueue(ScheduledJob {
                priority: JobPriority::P1VisiblePageRender,
                key: JobKey {
                    doc_id: sess.doc_id,
                    revision: rev,
                    page_index: page,
                    generation: self.generation,
                    kind: JobKind::FullPageRender {
                        dpi_milli,
                        original: false,
                    },
                },
                request: WorkerRequest::FullPageRender {
                    session: sess.clone(),
                    dpi: dpi_milli as f32 / 1000.0,
                    original: false,
                },
            });
        }

        // Trigger offline pure-Rust OCR automatically once per page if page has no native blocks or has raster content
        if !self.ocr_completed_pages.contains(&page) && self.ocr_inflight_pages.insert(page) {
            sched.enqueue(ScheduledJob {
                priority: JobPriority::P2PageOcrAndAnalysis,
                key: JobKey {
                    doc_id: sess.doc_id,
                    revision: rev,
                    page_index: page,
                    generation: self.generation,
                    kind: JobKind::PageOcr,
                },
                request: WorkerRequest::PageOcr {
                    session: sess.clone(),
                },
            });
        }

        // Queue P4 thumbnails
        for p in 0..self.page_count {
            if self.requested_thumbnails.insert((p, rev)) {
                sched.enqueue(ScheduledJob {
                    priority: JobPriority::P4Thumbnail,
                    key: JobKey {
                        doc_id: sess.doc_id,
                        revision: rev,
                        page_index: p,
                        generation: self.generation,
                        kind: JobKind::FullPageRender {
                            dpi_milli: 36_000,
                            original: false,
                        },
                    },
                    request: WorkerRequest::FullPageRender {
                        session: sess.clone(),
                        dpi: 36.0,
                        original: false,
                    },
                });
            }
        }
    }

    fn request_clean_surface(&mut self, block_id: BlockId, ppp: f32) {
        let (Some(sess), Some(sched)) = (&self.session, &self.scheduler) else {
            return;
        };
        let rev = sess.current_revision();
        if self
            .clean_surface_tex
            .as_ref()
            .is_some_and(|(bid, r, _)| *bid == block_id && *r == rev)
        {
            self.editor.notify_clean_surface_ready(block_id);
            return;
        }
        let dpi_milli = self.current_dpi_bucket(ppp);
        sched.enqueue(ScheduledJob {
            priority: JobPriority::P0ActiveEditCleanSurface,
            key: JobKey {
                doc_id: sess.doc_id,
                revision: rev,
                page_index: self.current_page,
                generation: self.generation,
                kind: JobKind::CleanEditingSurface {
                    block_id,
                    dpi_milli,
                },
            },
            request: WorkerRequest::CleanEditingSurface {
                session: sess.clone(),
                block_id,
                dpi: dpi_milli as f32 / 1000.0,
            },
        });
    }

    fn request_original_page_render(&mut self, page: u32) {
        let (Some(sess), Some(sched)) = (&self.session, &self.scheduler) else {
            return;
        };
        if !self.requested_originals.insert(page) {
            return;
        }
        let dpi_milli = self.current_dpi_bucket(1.25);
        sched.enqueue(ScheduledJob {
            priority: JobPriority::P1VisiblePageRender,
            key: JobKey {
                doc_id: sess.doc_id,
                revision: sess.current_revision(),
                page_index: page,
                generation: self.generation,
                kind: JobKind::FullPageRender {
                    dpi_milli,
                    original: true,
                },
            },
            request: WorkerRequest::FullPageRender {
                session: sess.clone(),
                dpi: dpi_milli as f32 / 1000.0,
                original: true,
            },
        });
    }

    fn request_region_repair(&mut self, page_rect: RectPt, erase_only: bool) {
        let (Some(sess), Some(sched)) = (&self.session, &self.scheduler) else {
            return;
        };
        let mut h = std::collections::hash_map::DefaultHasher::new();
        ((page_rect.x0 * 10.0) as i64).hash(&mut h);
        ((page_rect.y0 * 10.0) as i64).hash(&mut h);
        ((page_rect.x1 * 10.0) as i64).hash(&mut h);
        ((page_rect.y1 * 10.0) as i64).hash(&mut h);
        erase_only.hash(&mut h);
        let region_hash = h.finish();

        self.status_banner = Some(if erase_only {
            "正在计算纸纹并无痕擦除选区…".into()
        } else {
            "正在离线识别框选区域文字…".into()
        });

        sched.enqueue(ScheduledJob {
            priority: JobPriority::P0ActiveEditCleanSurface,
            key: JobKey {
                doc_id: sess.doc_id,
                revision: sess.current_revision(),
                page_index: self.current_page,
                generation: self.generation,
                kind: JobKind::RegionOcr { region_hash },
            },
            request: WorkerRequest::RegionOcr {
                session: sess.clone(),
                region_page_rect: page_rect,
                erase_only,
            },
        });
    }

    fn poll_worker_results(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.save_rx.try_recv() {
            match msg {
                AsyncSaveMessage::Completed {
                    doc_id,
                    path,
                    result,
                    close_after,
                } => match result {
                    Ok(outcome) => {
                        if let Some(sess) = &mut self.session {
                            if sess.doc_id == doc_id {
                                sess.mark_saved(outcome.saved_revision);
                                self.current_file_path = Some(path.clone());
                                self.file_baseline = Some(outcome.new_fingerprint);
                                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                                    self.document_title = name.to_string();
                                }
                                self.prefs.record_opened_path(&path);
                                save_user_preferences(&self.prefs);
                            }
                        }
                        self.status_banner = Some(format!(
                            "✓ 已成功保存至 {} ({:.1} KB)",
                            path.display(),
                            outcome.bytes_written as f64 / 1024.0
                        ));
                        if close_after && !self.has_unsaved_changes() {
                            self.allow_verified_close = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                    Err(err) => {
                        self.status_banner = Some(format!("⚠ 保存失败：{err}"));
                        self.show_close_modal = false;
                    }
                },
            }
        }

        let (Some(active), Some(sched)) = (self.active_view_identity(), &self.scheduler) else {
            return;
        };
        let completed: Vec<CompletedJob> = sched.drain_fresh_results(active);
        for job in completed {
            match (job.key.kind, job.payload) {
                (
                    JobKind::CleanEditingSurface { block_id, .. },
                    WorkerResultPayload::Bitmap(bmp),
                ) => {
                    let tex = bitmap_to_texture(ctx, "layer2_clean_surface", &bmp);
                    self.clean_surface_tex = Some((block_id, job.key.revision, tex));
                    self.editor.notify_clean_surface_ready(block_id);
                }
                (
                    JobKind::FullPageRender {
                        dpi_milli: 36_000,
                        original: false,
                    },
                    WorkerResultPayload::Bitmap(bmp),
                ) => {
                    let tex = bitmap_to_texture(
                        ctx,
                        &format!("thumb_p{}_r{}", job.key.page_index, job.key.revision.0),
                        &bmp,
                    );
                    self.thumbnail_textures
                        .insert((job.key.page_index, job.key.revision), tex);
                }
                (
                    JobKind::FullPageRender {
                        dpi_milli,
                        original: true,
                    },
                    WorkerResultPayload::Bitmap(bmp),
                ) => {
                    let _ = dpi_milli;
                    let tex = bitmap_to_texture(
                        ctx,
                        &format!("orig_p{}", job.key.page_index),
                        &bmp,
                    );
                    self.original_textures.insert(job.key.page_index, tex);
                }
                (
                    JobKind::FullPageRender {
                        dpi_milli,
                        original: false,
                    },
                    WorkerResultPayload::Bitmap(bmp),
                ) => {
                    let tex = bitmap_to_texture(
                        ctx,
                        &format!("page_p{}_r{}_{}", job.key.page_index, job.key.revision.0, dpi_milli),
                        &bmp,
                    );
                    self.page_textures
                        .insert((job.key.page_index, job.key.revision, dpi_milli), tex);
                }
                (JobKind::PageOcr, WorkerResultPayload::OcrBlocks(blocks)) => {
                    self.ocr_inflight_pages.remove(&job.key.page_index);
                    self.ocr_completed_pages.insert(job.key.page_index);
                    if let Some(sess) = &mut self.session {
                        let count = blocks.len();
                        if count > 0 {
                            sess.populate_detected_scan_blocks(job.key.page_index, blocks);
                            self.status_banner = Some(format!(
                                "离线 OCR 完成：本页识别出 {count} 处可编辑扫描文字区域（单击即可修改）"
                            ));
                        }
                    }
                }
                (
                    JobKind::RegionOcr { .. },
                    WorkerResultPayload::RegionBlock { block, erase_only },
                ) => {
                    let inserted_id = self.session.as_mut().map(|sess| {
                        let (new_id, _) = sess.insert_new_block(
                            job.key.page_index,
                            BlockEngineKind::ScannedImage,
                            block.current,
                            block.geometry,
                        );
                        new_id
                    });
                    if let Some(new_id) = inserted_id {
                        self.active_tool = ActiveTool::Edit;
                        self.on_revision_changed();
                        if erase_only {
                            self.status_banner = Some("✓ 已完成框选区域智能背景擦除".into());
                        } else {
                            if let Some(sess) = &self.session {
                                self.editor.begin_editing(sess, new_id, &mut self.catalog);
                            }
                            self.request_clean_surface(new_id, ctx.pixels_per_point());
                            self.status_banner = Some("已框选识别区域，可直接输入替换文字".into());
                        }
                    }
                }
                (_, WorkerResultPayload::Error(e)) => {
                    self.status_banner = Some(format!("后台任务提示：{e}"));
                }
                _ => {}
            }
        }
    }

    fn on_revision_changed(&mut self) {
        self.clean_surface_tex = None;
        self.canvas_state.prewarmed_block = None;
        self.original_textures.remove(&self.current_page);
        self.requested_originals.remove(&self.current_page);
        if let (Some(active), Some(sched)) = (self.active_view_identity(), &self.scheduler) {
            sched.prune_stale(active);
        }
        self.schedule_visible_page_jobs();
    }

    fn trigger_open_file_dialog(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("打开 PDF 文件")
            .add_filter("PDF 文档 (*.pdf)", &["pdf"])
            .pick_file()
        {
            let _ = self.open_pdf_from_disk(&path);
        }
    }

    fn commit_active_draft_if_any(&mut self) {
        if self.editor.is_active() {
            if let Some(sess) = &mut self.session {
                if self.editor.commit_to_document(sess).is_some() {
                    self.on_revision_changed();
                }
            }
            self.canvas_state.toolbar_anchor = None;
        }
    }

    fn trigger_save(&mut self, force_save_as: bool, close_after: bool, ctx: &egui::Context) {
        self.commit_active_draft_if_any();
        let Some(sess) = self.session.clone() else {
            return;
        };

        let target_path = if force_save_as || self.current_file_path.is_none() {
            let default_name = if self.document_title.ends_with(".pdf") {
                self.document_title.clone()
            } else {
                format!("{}.pdf", self.document_title)
            };
            rfd::FileDialog::new()
                .set_title("保存 PDF 文件")
                .set_file_name(&default_name)
                .add_filter("PDF 文档 (*.pdf)", &["pdf"])
                .save_file()
        } else {
            self.current_file_path.clone()
        };

        let Some(dest) = target_path else {
            return;
        };

        if self.has_digital_signature
            && self.current_file_path.as_ref() == Some(&dest)
            && self.show_signature_confirm_modal.is_none()
        {
            self.show_signature_confirm_modal = Some(dest);
            return;
        }

        self.spawn_background_save(sess, dest, force_save_as, close_after, ctx.clone());
    }

    fn spawn_background_save(
        &mut self,
        sess_snapshot: DocumentSession,
        dest: PathBuf,
        is_save_as: bool,
        close_after: bool,
        ctx: egui::Context,
    ) {
        let baseline = if is_save_as || self.current_file_path.as_ref() != Some(&dest) {
            None
        } else {
            self.file_baseline
        };
        let coord = self.save_coordinator.clone();
        let tx = self.save_tx.clone();
        let doc_id = sess_snapshot.doc_id;
        self.status_banner = Some("正在校验并原子写入 PDF 文件…".into());

        thread::spawn(move || {
            let res = coord
                .save_session_to_path(sess_snapshot, &dest, baseline)
                .map_err(|e| e.to_string());
            let _ = tx.send(AsyncSaveMessage::Completed {
                doc_id,
                path: dest,
                result: res,
                close_after,
            });
            ctx.request_repaint();
        });
    }

    fn trigger_export_png(&mut self) {
        self.commit_active_draft_if_any();
        let Some(sess) = &self.session else {
            return;
        };
        let default_png = format!(
            "{}_第{}页.png",
            self.document_title.trim_end_matches(".pdf"),
            self.current_page + 1
        );
        let Some(dest) = rfd::FileDialog::new()
            .set_title("导出当前页为高清 PNG 图片")
            .set_file_name(&default_png)
            .add_filter("PNG 图像 (*.png)", &["png"])
            .save_file()
        else {
            return;
        };

        match PageRenderer::export_page_png_bytes(
            sess,
            sess.current_revision(),
            self.current_page,
            200.0,
            &mut self.catalog,
        )
        .and_then(|png| fs::write(&dest, png).map_err(PdfCoreError::Io))
        {
            Ok(()) => {
                self.status_banner = Some(format!("✓ 已导出高清页面图片至 {}", dest.display()));
            }
            Err(e) => {
                self.status_banner = Some(format!("⚠ 导出 PNG 失败：{e}"));
            }
        }
    }

    fn perform_undo(&mut self) {
        if self.editor.is_active() {
            self.editor.undo_draft(&mut self.catalog);
        } else if let Some(sess) = &mut self.session {
            if sess.undo().is_some() {
                self.on_revision_changed();
            }
        }
    }

    fn perform_redo(&mut self) {
        if self.editor.is_active() {
            self.editor.redo_draft(&mut self.catalog);
        } else if let Some(sess) = &mut self.session {
            if sess.redo().is_some() {
                self.on_revision_changed();
            }
        }
    }

    fn render_top_command_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let top_frame = egui::Frame::NONE
            .fill(self.tokens.app_chrome)
            .inner_margin(egui::Margin::symmetric(14, 7))
            .stroke(egui::Stroke::new(1.0, self.tokens.hairline_border));

        egui::Panel::top("pdf_top_command_bar")
            .exact_size(48.0)
            .frame(top_frame)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    if ui
                        .button("打开")
                        .on_hover_text("打开本地 PDF 文档 (Ctrl+O)")
                        .clicked()
                    {
                        self.trigger_open_file_dialog();
                    }

                    let has_doc = self.session.is_some();
                    if ui
                        .add_enabled(has_doc, egui::Button::new("保存"))
                        .on_hover_text("保存修改 (Ctrl+S)")
                        .clicked()
                    {
                        self.trigger_save(false, false, &ctx);
                    }

                    ui.separator();

                    let can_undo = self.editor.is_active()
                        || self.session.as_ref().is_some_and(|s| s.can_undo());
                    let can_redo = self.editor.is_active()
                        || self.session.as_ref().is_some_and(|s| s.can_redo());

                    if ui
                        .add_enabled(can_undo, egui::Button::new("↶ 撤销"))
                        .on_hover_text("撤销 (Ctrl+Z)")
                        .clicked()
                    {
                        self.perform_undo();
                    }
                    if ui
                        .add_enabled(can_redo, egui::Button::new("↷ 重做"))
                        .on_hover_text("重做 (Ctrl+Y / Ctrl+Shift+Z)")
                        .clicked()
                    {
                        self.perform_redo();
                    }

                    if has_doc {
                        ui.separator();
                        let rail_lbl = if self.prefs.show_thumbnails {
                            "隐藏页栏"
                        } else {
                            "显示页栏"
                        };
                        if ui
                            .button(rail_lbl)
                            .on_hover_text("展开或收起左侧页面缩略图导航栏")
                            .clicked()
                        {
                            self.prefs.show_thumbnails = !self.prefs.show_thumbnails;
                            save_user_preferences(&self.prefs);
                        }
                    }

                    // Centered filename + dirty dot
                    let title_txt = if self.session.is_some() {
                        let dirty_dot = if self.has_unsaved_changes() { "  •" } else { "" };
                        format!("{}{}", self.document_title, dirty_dot)
                    } else {
                        "PDF 编辑器 · 纯本地双引擎".to_string()
                    };
                    ui.add_space((ui.available_width() * 0.18).max(8.0));
                    ui.label(
                        egui::RichText::new(title_txt)
                            .size(14.5)
                            .strong()
                            .color(self.tokens.text_primary),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // `⋯` Overflow & Settings Menu
                        ui.menu_button("⋯", |ui| {
                            ui.label(egui::RichText::new("界面外观").strong());
                            for pref in [
                                ThemePreference::System,
                                ThemePreference::Dark,
                                ThemePreference::Light,
                            ] {
                                if ui
                                    .selectable_label(self.theme_pref == pref, pref.label())
                                    .clicked()
                                {
                                    self.theme_pref = pref;
                                    self.prefs.set_theme_preference(pref);
                                    save_user_preferences(&self.prefs);
                                    self.tokens = apply_modern_theme(&ctx, pref);
                                }
                            }
                            ui.separator();
                            ui.label(egui::RichText::new("电子文本段落聚合").strong());
                            if ui
                                .selectable_label(
                                    self.granularity == LayoutGranularity::Paragraph,
                                    "按自然段落编辑（自动换行重排）",
                                )
                                .clicked()
                            {
                                self.granularity = LayoutGranularity::Paragraph;
                            }
                            if ui
                                .selectable_label(
                                    self.granularity == LayoutGranularity::SingleLine,
                                    "按单行独立编辑（适合复杂表格/表单）",
                                )
                                .clicked()
                            {
                                self.granularity = LayoutGranularity::SingleLine;
                            }
                            ui.separator();
                            if ui
                                .checkbox(&mut self.prefs.record_recent, "在欢迎页记录最近打开的文件")
                                .changed()
                            {
                                if !self.prefs.record_recent {
                                    self.prefs.clear_recent();
                                }
                                save_user_preferences(&self.prefs);
                            }
                            if ui.button("清空最近打开记录").clicked() {
                                self.prefs.clear_recent();
                                save_user_preferences(&self.prefs);
                                ui.close();
                            }
                        });

                        // `导出 ▾` Menu (strictly v1 scope: Save As PDF + Export Page PNG)
                        ui.add_enabled_ui(has_doc, |ui| {
                            ui.menu_button("导出 ▾", |ui| {
                                if ui.button("另存为 PDF… (Ctrl+Shift+S)").clicked() {
                                    ui.close();
                                    self.trigger_save(true, false, &ctx);
                                }
                                if ui.button("导出当前页为 PNG 图片…").clicked() {
                                    ui.close();
                                    self.trigger_export_png();
                                }
                            });
                        });

                        // `对比原稿` (supports click-to-toggle AND press-and-hold!)
                        if has_doc {
                            let cmp_btn = egui::Button::new(
                                egui::RichText::new("对比原稿").color(
                                    if self.viewport.comparing_original {
                                        self.tokens.scan_accent
                                    } else {
                                        self.tokens.text_primary
                                    },
                                ),
                            );
                            let cmp_resp = ui
                                .add(cmp_btn)
                                .on_hover_text("按住或单击对比原始未修改页面（快捷键 Alt+\\，不丢失当前草稿）");
                            if cmp_resp.clicked() {
                                self.compare_toggle_latched = !self.compare_toggle_latched;
                                self.set_compare_original(self.compare_toggle_latched);
                            } else if cmp_resp.is_pointer_button_down_on() {
                                self.set_compare_original(true);
                            } else if !self.compare_toggle_latched
                                && self.viewport.comparing_original
                                && !ctx.input(|i| i.key_down(egui::Key::Backslash))
                            {
                                self.set_compare_original(false);
                            }
                        }
                    });
                });
            });
    }

    fn render_bottom_status_bar(&mut self, ui: &mut egui::Ui) {
        let bar_frame = egui::Frame::NONE
            .fill(self.tokens.app_chrome)
            .inner_margin(egui::Margin::symmetric(14, 4))
            .stroke(egui::Stroke::new(1.0, self.tokens.hairline_border));

        egui::Panel::bottom("pdf_bottom_status_bar")
            .exact_size(28.0)
            .frame(bar_frame)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    if let Some(sess) = &self.session {
                        ui.label(
                            egui::RichText::new(format!(
                                "第 {} / {} 页",
                                self.current_page + 1,
                                self.page_count
                            ))
                            .size(12.5)
                            .strong(),
                        );
                        ui.separator();

                        let blocks = sess.blocks_on_page(self.current_page);
                        let vec_cnt = blocks
                            .iter()
                            .filter(|b| b.engine == BlockEngineKind::NativeVector)
                            .count();
                        let scan_cnt = blocks
                            .iter()
                            .filter(|b| b.engine == BlockEngineKind::ScannedImage)
                            .count();

                        let cap_text = if self.ocr_inflight_pages.contains(&self.current_page) {
                            "⟳ 正在离线识别本页扫描文字…（可自由滚动或框选修复）".to_string()
                        } else if vec_cnt > 0 && scan_cnt > 0 {
                            format!("混合页面 · 电子段落 {vec_cnt} 处 / 扫描段落 {scan_cnt} 处")
                        } else if vec_cnt > 0 {
                            format!("电子文本 · 可直接编辑 ({vec_cnt} 处段落)")
                        } else if scan_cnt > 0 {
                            format!("扫描文档 · 离线 OCR 就绪 ({scan_cnt} 处区域)")
                        } else if self.assets.models_dir.is_none() {
                            "未检测到离线 OCR 模型 · 仍可使用「框选修复」智能擦除或双击插入文字".to_string()
                        } else {
                            "双击空白处可插入新段落 · 或使用「框选修复」选区识别".to_string()
                        };
                        ui.label(
                            egui::RichText::new(cap_text)
                                .size(12.0)
                                .color(self.tokens.text_muted),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("所有处理均在本机离线完成 · 零网络上传")
                                .size(12.0)
                                .color(self.tokens.text_muted),
                        );
                    }

                    if let Some(msg) = &self.status_banner {
                        ui.separator();
                        ui.label(
                            egui::RichText::new(msg)
                                .size(12.0)
                                .color(self.tokens.vector_accent),
                        );
                    }

                    if self.session.is_some() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button("适应页宽")
                                .on_hover_text("自动缩放页面宽度以匹配当前窗口")
                                .clicked()
                            {
                                let pw = self
                                    .page_specs
                                    .get(self.current_page as usize)
                                    .map(|s| s.media_box.width())
                                    .unwrap_or(595.0);
                                let avail = ui.ctx().content_rect().size()
                                    - egui::vec2(if self.prefs.show_thumbnails { 160.0 } else { 0.0 }, 90.0);
                                self.viewport.fit_page_width(avail, pw);
                                self.schedule_visible_page_jobs();
                            }
                            if ui
                                .button("+")
                                .on_hover_text("放大视图")
                                .clicked()
                            {
                                self.viewport.zoom = (self.viewport.zoom * 1.15).clamp(0.35, 4.0);
                                self.schedule_visible_page_jobs();
                            }
                            if ui
                                .button(format!("{:.0}%", self.viewport.zoom * 100.0))
                                .on_hover_text("点击重置为 100% 实际大小 (Ctrl+0)")
                                .clicked()
                            {
                                self.viewport.zoom = 1.0;
                                self.schedule_visible_page_jobs();
                            }
                            if ui
                                .button("−")
                                .on_hover_text("缩小视图")
                                .clicked()
                            {
                                self.viewport.zoom = (self.viewport.zoom / 1.15).clamp(0.35, 4.0);
                                self.schedule_visible_page_jobs();
                            }
                        });
                    }
                });
            });
    }

    fn render_thumbnail_rail(&mut self, ui: &mut egui::Ui) {
        let Some(sess) = &self.session else {
            return;
        };
        if !self.prefs.show_thumbnails {
            return;
        }
        let rev = sess.current_revision();
        let rail_frame = egui::Frame::NONE
            .fill(self.tokens.app_chrome)
            .inner_margin(egui::Margin::symmetric(10, 10))
            .stroke(egui::Stroke::new(1.0, self.tokens.hairline_border));

        let mut clicked_page = None;
        egui::Panel::left("pdf_thumbnail_rail")
            .size_range(128.0..=180.0)
            .frame(rail_frame)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("页面  {}", self.page_count))
                            .size(13.0)
                            .strong(),
                    );
                });
                ui.add_space(6.0);
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for p in 0..self.page_count {
                        let is_cur = p == self.current_page;
                        let thumb_w = (ui.available_width() - 8.0).max(88.0);
                        let aspect = self
                            .page_specs
                            .get(p as usize)
                            .map(|s| {
                                let w = s.media_box.width().max(1.0);
                                let h = s.media_box.height().max(1.0);
                                (h / w) as f32
                            })
                            .unwrap_or(1.414);
                        let thumb_size = egui::vec2(thumb_w, (thumb_w * aspect).clamp(64.0, 190.0));
                        let (rect, resp) =
                            ui.allocate_exact_size(thumb_size, egui::Sense::click());
                        ui.painter()
                            .rect_filled(rect, egui::CornerRadius::same(4), egui::Color32::WHITE);
                        if let Some(tex) = self.thumbnail_textures.get(&(p, rev)) {
                            ui.painter().image(
                                tex.id(),
                                rect.shrink(1.0),
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                egui::Color32::WHITE,
                            );
                        }
                        let stroke = if is_cur {
                            egui::Stroke::new(2.0, self.tokens.vector_accent)
                        } else if resp.hovered() {
                            egui::Stroke::new(1.2, self.tokens.vector_accent.gamma_multiply(0.6))
                        } else {
                            egui::Stroke::new(1.0, self.tokens.hairline_border)
                        };
                        ui.painter().rect_stroke(
                            rect,
                            egui::CornerRadius::same(4),
                            stroke,
                            egui::StrokeKind::Outside,
                        );
                        if resp.clicked() && p != self.current_page {
                            clicked_page = Some(p);
                        }

                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new(format!("{}", p + 1))
                                    .size(12.0)
                                    .color(if is_cur {
                                        self.tokens.vector_accent
                                    } else {
                                        self.tokens.text_muted
                                    }),
                            );
                        });
                        ui.add_space(8.0);
                    }
                });
            });

        if let Some(target_p) = clicked_page {
            self.commit_active_draft_if_any();
            self.current_page = target_p;
            self.schedule_visible_page_jobs();
        }
    }

    fn render_welcome_screen(&mut self, ui: &mut egui::Ui) {
        let avail = ui.available_rect_before_wrap();
        ui.painter()
            .rect_filled(avail, egui::CornerRadius::ZERO, self.tokens.canvas_backdrop);

        let card_w = 580.0f32.min(avail.width() - 32.0);
        let card_rect = egui::Rect::from_center_size(avail.center(), egui::vec2(card_w, 460.0));

        let card_frame = egui::Frame::NONE
            .fill(self.tokens.surface_elevated)
            .stroke(egui::Stroke::new(1.0, self.tokens.hairline_border))
            .corner_radius(egui::CornerRadius::same(14))
            .inner_margin(egui::Margin::symmetric(32, 28))
            .shadow(egui::Shadow {
                offset: [0, 8],
                blur: 24,
                spread: 0,
                color: egui::Color32::from_black_alpha(if self.tokens.is_dark { 120 } else { 28 }),
            });

        let mut open_recent_path: Option<PathBuf> = None;

        ui.scope_builder(egui::UiBuilder::new().max_rect(card_rect), |ui| {
            card_frame.show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    // Vector PDF document icon illustration
                    let (ico_rect, _) =
                        ui.allocate_exact_size(egui::vec2(54.0, 62.0), egui::Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(
                        ico_rect,
                        egui::CornerRadius::same(8),
                        self.tokens.vector_accent.gamma_multiply(0.16),
                    );
                    p.rect_stroke(
                        ico_rect,
                        egui::CornerRadius::same(8),
                        egui::Stroke::new(1.6, self.tokens.vector_accent),
                        egui::StrokeKind::Inside,
                    );
                    for i in 0..3 {
                        let y = ico_rect.min.y + 20.0 + i as f32 * 11.0;
                        p.line_segment(
                            [
                                egui::pos2(ico_rect.min.x + 12.0, y),
                                egui::pos2(ico_rect.max.x - 12.0 - (i as f32 * 4.0), y),
                            ],
                            egui::Stroke::new(2.0, self.tokens.vector_accent),
                        );
                    }

                    ui.add_space(12.0);
                    ui.label(
                        egui::RichText::new("直接编辑 PDF")
                            .size(24.0)
                            .strong()
                            .color(self.tokens.text_primary),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("像编辑文档一样直接修改文字、自动换行重排，或无痕修复扫描文档")
                            .size(14.0)
                            .color(self.tokens.text_muted),
                    );
                    ui.add_space(18.0);

                    let open_btn = egui::Button::new(
                        egui::RichText::new("  打开 PDF 文件…  ")
                            .size(15.0)
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(self.tokens.vector_accent)
                    .min_size(egui::vec2(210.0, 40.0));
                    if ui
                        .add(open_btn)
                        .on_hover_text("选择本地 PDF 文件打开，或直接将 PDF 拖入窗口任意位置")
                        .clicked()
                    {
                        self.trigger_open_file_dialog();
                    }

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let pad = ((ui.available_width() - 370.0) * 0.5).max(0.0);
                        ui.add_space(pad);
                        if ui
                            .button("体验电子合同编辑示例")
                            .on_hover_text("一键生成并打开带彩色卡片与分栏表格的中文矢量 PDF 示例")
                            .clicked()
                        {
                            let bytes = generate_electronic_contract_sample(&mut self.catalog);
                            let _ = self.open_pdf_bytes(
                                "技术服务与软件定制合同（示例）.pdf".into(),
                                None,
                                bytes,
                                None,
                            );
                        }
                        if ui
                            .button("体验扫描件离线 OCR 示例")
                            .on_hover_text("一键生成带纸纹噪点与签章横线的扫描件 PDF，测试纯本地 OCR 与背景修复")
                            .clicked()
                        {
                            let bytes = generate_scanned_agreement_sample(&mut self.catalog);
                            let _ = self.open_pdf_bytes(
                                "房屋租赁补充协议（扫描示例）.pdf".into(),
                                None,
                                bytes,
                                None,
                            );
                        }
                    });

                    ui.add_space(14.0);
                    ui.label(
                        egui::RichText::new("🔒 所有处理均在本机离线完成 · 支持拖拽 PDF 到此窗口")
                            .size(12.5)
                            .color(self.tokens.text_muted),
                    );

                    if !self.prefs.recent_files.is_empty() {
                        ui.add_space(14.0);
                        ui.separator();
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("最近打开的文件")
                                    .size(12.5)
                                    .strong()
                                    .color(self.tokens.text_muted),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .small_button("清空")
                                        .on_hover_text("清除最近打开列表")
                                        .clicked()
                                    {
                                        self.prefs.clear_recent();
                                        save_user_preferences(&self.prefs);
                                    }
                                },
                            );
                        });
                        egui::ScrollArea::vertical()
                            .max_height(96.0)
                            .show(ui, |ui| {
                                for item in &self.prefs.recent_files {
                                    if ui
                                        .selectable_label(false, &item.display_name)
                                        .on_hover_text(item.path.display().to_string())
                                        .clicked()
                                    {
                                        open_recent_path = Some(item.path.clone());
                                    }
                                }
                            });
                    }
                });
            });
        });

        if let Some(p) = open_recent_path {
            let _ = self.open_pdf_from_disk(&p);
        }
    }

    fn render_floating_tool_pill(&mut self, ctx: &egui::Context, canvas_rect: egui::Rect) {
        let pill_w = 276.0f32;
        let pos = egui::pos2(
            canvas_rect.center().x - pill_w * 0.5,
            canvas_rect.min.y + 12.0,
        );
        let pill_frame = egui::Frame::NONE
            .fill(self.tokens.surface_elevated)
            .stroke(egui::Stroke::new(1.0, self.tokens.hairline_border))
            .corner_radius(egui::CornerRadius::same(18))
            .inner_margin(egui::Margin::symmetric(10, 5))
            .shadow(egui::Shadow {
                offset: [0, 3],
                blur: 12,
                spread: 0,
                color: egui::Color32::from_black_alpha(if self.tokens.is_dark { 95 } else { 28 }),
            });

        egui::Area::new(egui::Id::unique("pdf_three_tool_pill"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                pill_frame.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for tool in [
                            ActiveTool::Edit,
                            ActiveTool::RegionRepair,
                            ActiveTool::HandPan,
                        ] {
                            let selected = self.active_tool == tool;
                            if ui
                                .selectable_label(
                                    selected,
                                    egui::RichText::new(format!("  {}  ", tool.label()))
                                        .size(13.5)
                                        .strong(),
                                )
                                .on_hover_text(tool.tooltip())
                                .clicked()
                            {
                                if tool != ActiveTool::Edit {
                                    self.commit_active_draft_if_any();
                                }
                                self.active_tool = tool;
                            }
                        }

                        if self.active_tool == ActiveTool::RegionRepair {
                            ui.separator();
                            let mode_lbl = if self.canvas_state.region_erase_only_mode {
                                "模式：直接擦除"
                            } else {
                                "模式：识别改字"
                            };
                            if ui
                                .button(egui::RichText::new(mode_lbl).size(12.5))
                                .on_hover_text("点击切换框选后的动作：离线 OCR 识别并改字，或直接智能修复底纹擦除")
                                .clicked()
                            {
                                self.canvas_state.region_erase_only_mode =
                                    !self.canvas_state.region_erase_only_mode;
                            }
                        }
                    });
                });

                // First-open dismissible onboarding hint
                if !self.prefs.dismissed_first_open_hint {
                    ui.add_space(6.0);
                    egui::Frame::NONE
                        .fill(self.tokens.surface_elevated)
                        .stroke(egui::Stroke::new(1.0, self.tokens.vector_accent))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(10, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("单击文字即可直接编辑 · 拖动边框可调整段落宽度")
                                        .size(12.0)
                                        .color(self.tokens.text_muted),
                                );
                                if ui.small_button("知道了").clicked() {
                                    self.prefs.dismissed_first_open_hint = true;
                                    save_user_preferences(&self.prefs);
                                }
                            });
                        });
                }
            });
    }

    fn render_modals_and_drop_overlay(&mut self, ctx: &egui::Context) {
        // 1. Drag-and-drop file handling anywhere in window
        let (hovered_files, dropped_files) = ctx.input(|i| {
            (
                !i.raw.hovered_files.is_empty(),
                i.raw.dropped_files.clone(),
            )
        });
        if hovered_files {
            let screen = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Tooltip,
                egui::Id::unique("pdf_drop_overlay"),
            ));
            painter.rect_filled(
                screen,
                egui::CornerRadius::ZERO,
                egui::Color32::from_rgba_unmultiplied(0x12, 0x18, 0x26, 175),
            );
            painter.rect_stroke(
                screen.shrink(20.0),
                egui::CornerRadius::same(14),
                egui::Stroke::new(2.5, self.tokens.vector_accent),
                egui::StrokeKind::Inside,
            );
            painter.text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                "松开鼠标即可在本地打开此 PDF 文档",
                egui::FontId::new(20.0, egui::FontFamily::Proportional),
                egui::Color32::WHITE,
            );
        }
        for f in dropped_files {
            let _ = self.open_pdf_from_disk(f.path());
            break;
        }

        // 2. Password prompt modal for user-password encrypted PDFs
        let mut submit_pw: Option<(String, Option<PathBuf>, Vec<u8>, String)> = None;
        let mut cancel_pw = false;
        if let Some(pw_state) = &mut self.password_modal {
            egui::Window::new("受密码保护的 PDF 文档")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!(
                        "「{}」需要输入打开密码才能在本机解密阅读与编辑：",
                        pw_state.display_name
                    ));
                    ui.add_space(6.0);
                    let edit_resp = ui.add(
                        egui::TextEdit::singleline(&mut pw_state.password_input)
                            .password(true)
                            .hint_text("请输入 PDF 密码"),
                    );
                    if let Some(err) = &pw_state.error_msg {
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new(err).color(egui::Color32::LIGHT_RED));
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let enter_hit =
                            edit_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.button("解锁并打开").clicked() || enter_hit {
                            submit_pw = Some((
                                pw_state.display_name.clone(),
                                pw_state.path.clone(),
                                pw_state.raw_bytes.clone(),
                                pw_state.password_input.clone(),
                            ));
                        }
                        if ui.button("取消").clicked() {
                            cancel_pw = true;
                        }
                    });
                });
        }
        if cancel_pw {
            self.password_modal = None;
        } else if let Some((name, path, bytes, pw)) = submit_pw {
            let _ = self.open_pdf_bytes(name, path, bytes, Some(&pw));
        }

        // 3. Digital signature overwrite confirmation modal
        if let Some(dest) = self.show_signature_confirm_modal.clone() {
            egui::Window::new("数字签名失效确认")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("原 PDF 含有密码学数字签名。保存修改后的内容会使原数字签名失效。");
                    ui.label("建议选择「另存为新文件」保留原始签名件，或确认覆盖保存：");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("另存为新文件…").clicked() {
                            self.show_signature_confirm_modal = None;
                            self.trigger_save(true, false, ctx);
                        }
                        if ui.button("确认覆盖保存").clicked() {
                            self.show_signature_confirm_modal = None;
                            if let Some(sess) = self.session.clone() {
                                self.spawn_background_save(sess, dest, false, false, ctx.clone());
                            }
                        }
                        if ui.button("取消").clicked() {
                            self.show_signature_confirm_modal = None;
                        }
                    });
                });
        }

        // 4. Unsaved changes / in-flight save close protection
        if ctx.input(|i| i.viewport().close_requested()) {
            match self.evaluate_close_request(false) {
                CloseDecision::AllowImmediateClose => {}
                CloseDecision::WaitInflightSave => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.status_banner = Some("正在完成文件落盘保存，请稍候…".into());
                }
                CloseDecision::PromptUnsavedChanges => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.show_close_modal = true;
                }
            }
        }

        if self.show_close_modal {
            egui::Window::new("尚未保存修改")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!(
                        "您对「{}」所做的修改尚未保存，关闭前是否保存？",
                        self.document_title
                    ));
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui.button("保存并关闭").clicked() {
                            self.show_close_modal = false;
                            self.trigger_save(false, true, ctx);
                        }
                        if ui.button("不保存直接关闭").clicked() {
                            self.show_close_modal = false;
                            self.allow_verified_close = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if ui.button("取消").clicked() {
                            self.show_close_modal = false;
                        }
                    });
                });
        }
    }
}

impl eframe::App for PdfEditorApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_worker_results(&ctx);

        if self.theme_pref == ThemePreference::System {
            self.tokens = apply_modern_theme(&ctx, ThemePreference::System);
        }

        // Global window focus blur check: preserve uncommitted draft on Alt-Tab!
        if ctx.input(|i| !i.focused) {
            self.editor.on_window_focus_lost();
        }

        // Global keyboard shortcuts
        let shortcuts = ctx.input(|i| {
            poll_global_shortcuts(i, self.editor.is_active(), self.editor.ime.is_composing())
        });
        for sc in shortcuts {
            match sc {
                AppShortcut::OpenFile => self.trigger_open_file_dialog(),
                AppShortcut::Save => self.trigger_save(false, false, &ctx),
                AppShortcut::SaveAs => self.trigger_save(true, false, &ctx),
                AppShortcut::Undo => self.perform_undo(),
                AppShortcut::Redo => self.perform_redo(),
                AppShortcut::ActualSizeZoom => {
                    self.viewport.zoom = 1.0;
                    self.schedule_visible_page_jobs();
                }
                AppShortcut::CompareOriginalHold(active) => {
                    if !self.compare_toggle_latched {
                        self.set_compare_original(active);
                    }
                }
                AppShortcut::CommitEdit | AppShortcut::CancelOrEscape => {}
            }
        }

        self.render_top_command_bar(ui);
        self.render_bottom_status_bar(ui);
        self.render_thumbnail_rail(ui);

        let central_frame = egui::Frame::NONE.fill(self.tokens.canvas_backdrop);
        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ui, |ui| {
                if self.session.is_none() {
                    self.render_welcome_screen(ui);
                } else {
                    let canvas_rect = ui.available_rect_before_wrap();
                    let ppp = ui.ctx().pixels_per_point();
                    let target_dpi = self.current_dpi_bucket(ppp);
                    let rev = self.session.as_ref().unwrap().current_revision();

                    // Ensure current zoom DPI bucket is scheduled
                    if !self
                        .page_textures
                        .contains_key(&(self.current_page, rev, target_dpi))
                    {
                        if let (Some(sess), Some(sched)) = (&self.session, &self.scheduler) {
                            if self
                                .requested_page_renders
                                .insert((self.current_page, rev, target_dpi))
                            {
                                sched.enqueue(ScheduledJob {
                                    priority: JobPriority::P1VisiblePageRender,
                                    key: JobKey {
                                        doc_id: sess.doc_id,
                                        revision: rev,
                                        page_index: self.current_page,
                                        generation: self.generation,
                                        kind: JobKind::FullPageRender {
                                            dpi_milli: target_dpi,
                                            original: false,
                                        },
                                    },
                                    request: WorkerRequest::FullPageRender {
                                        session: sess.clone(),
                                        dpi: target_dpi as f32 / 1000.0,
                                        original: false,
                                    },
                                });
                            }
                        }
                    }

                    // Pick exact DPI texture or smooth progressive fallback texture from nearest DPI
                    let base_tex = self
                        .page_textures
                        .get(&(self.current_page, rev, target_dpi))
                        .or_else(|| {
                            self.page_textures
                                .iter()
                                .filter(|((p, r, _), _)| *p == self.current_page && *r == rev)
                                .min_by_key(|((_, _, d), _)| d.abs_diff(target_dpi))
                                .map(|(_, t)| t)
                        })
                        .or_else(|| self.thumbnail_textures.get(&(self.current_page, rev)));

                    let orig_tex = self.original_textures.get(&self.current_page);
                    let clean_tex = self
                        .clean_surface_tex
                        .as_ref()
                        .filter(|(_, r, _)| *r == rev)
                        .map(|(bid, _, t)| (*bid, t));
                    let box_spec = self
                        .page_specs
                        .get(self.current_page as usize)
                        .copied()
                        .unwrap_or(PageBoxSpec {
                            media_box: RectPt::new(0.0, 0.0, 595.0, 842.0),
                            crop_box: None,
                            rotation: PageRotation::Deg0,
                            user_unit: 1.0,
                        });

                    let canvas_events = {
                        let sess_mut = self.session.as_mut().unwrap();
                        let mut cctx = CanvasRenderContext {
                            session: sess_mut,
                            page_index: self.current_page,
                            page_box_spec: box_spec,
                            active_tool: self.active_tool,
                            viewport: &mut self.viewport,
                            editor: &mut self.editor,
                            catalog: &mut self.catalog,
                            available_families: &self.available_families,
                            base_page_tex: base_tex,
                            original_page_tex: orig_tex,
                            clean_surface_tex: clean_tex,
                            state: &mut self.canvas_state,
                            tokens: self.tokens,
                        };
                        render_document_canvas(ui, &mut cctx)
                    };

                    for ev in canvas_events {
                        match ev {
                            CanvasEvent::RequestCleanSurface(bid) => {
                                self.request_clean_surface(bid, ppp);
                            }
                            CanvasEvent::RevisionChanged => {
                                self.on_revision_changed();
                            }
                            CanvasEvent::RequestRegionRepair {
                                page_rect,
                                erase_only,
                            } => {
                                self.request_region_repair(page_rect, erase_only);
                            }
                            CanvasEvent::StatusNotice(msg) => {
                                self.status_banner = Some(msg);
                            }
                        }
                    }

                    self.render_floating_tool_pill(&ctx, canvas_rect);
                }
            });

        self.render_modals_and_drop_overlay(&ctx);
    }
}

fn extract_all_page_specs(doc_opt: Option<&Document>, page_count: u32) -> Vec<PageBoxSpec> {
    let mut out = Vec::with_capacity(page_count as usize);
    for p in 0..page_count {
        let spec = doc_opt
            .and_then(|d| resolve_page_object_id(d, p).ok().map(|pid| extract_page_box_spec(d, pid)))
            .unwrap_or(PageBoxSpec {
                media_box: RectPt::new(0.0, 0.0, 595.0, 842.0),
                crop_box: None,
                rotation: PageRotation::Deg0,
                user_unit: 1.0,
            });
        out.push(spec);
    }
    out
}

fn bitmap_to_texture(
    ctx: &egui::Context,
    name: &str,
    bmp: &RgbaBitmap,
) -> egui::TextureHandle {
    let img = egui::ColorImage::from_rgba_unmultiplied(
        [bmp.width as usize, bmp.height as usize],
        &bmp.pixels,
    );
    ctx.load_texture(name, img, egui::TextureOptions::LINEAR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_core::content::interpret_page;
    use pdf_core::document::{BlockContent, ColorRgba, RichSpan, TextAlignment};
    use pdf_core::export::{materialize_revision, validate_pdf_bytes};
    use pdf_core::scan::{OcrBackend, TractPaddleOcr};

    #[test]
    fn test_compare_original_preserves_zoom_scroll_and_active_draft() {
        let mut app = PdfEditorApp::new_headless();
        let pdf_bytes = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        app.open_pdf_bytes("sample.pdf".into(), None, pdf_bytes, None)
            .unwrap();

        app.viewport.zoom = 1.75;
        app.viewport.pan_offset = egui::vec2(-42.0, -88.0);

        let first_block = app.session.as_ref().unwrap().blocks_on_page(0)[0].id;
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), first_block, &mut app.catalog);
        app.editor
            .handle_text_insert("【未提交草稿保留测试】", 1.0, &mut app.catalog);
        let rev_before = app.session.as_ref().unwrap().current_revision();

        app.set_compare_original(true);
        assert!(app.viewport.comparing_original);
        assert_eq!(app.viewport.zoom, 1.75);
        assert_eq!(app.viewport.pan_offset, egui::vec2(-42.0, -88.0));
        assert!(app.editor.is_active());
        assert!(app
            .editor
            .draft_plain_text()
            .contains("【未提交草稿保留测试】"));
        assert_eq!(app.session.as_ref().unwrap().current_revision(), rev_before);

        app.set_compare_original(false);
        assert!(!app.viewport.comparing_original);
        assert!(app
            .editor
            .draft_plain_text()
            .contains("【未提交草稿保留测试】"));
    }

    #[test]
    fn test_close_requested_blocks_during_inflight_save_or_dirty_revision() {
        let mut app = PdfEditorApp::new_headless();
        assert_eq!(
            app.evaluate_close_request(false),
            CloseDecision::AllowImmediateClose
        );

        let pdf_bytes = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        app.open_pdf_bytes("sample.pdf".into(), None, pdf_bytes, None)
            .unwrap();

        // Clean unopened/unedited revision -> immediate close allowed unless save in flight
        assert_eq!(
            app.evaluate_close_request(false),
            CloseDecision::AllowImmediateClose
        );
        assert_eq!(
            app.evaluate_close_request(true),
            CloseDecision::WaitInflightSave
        );

        // Uncommitted modified active draft -> must block close and prompt!
        let bid = app.session.as_ref().unwrap().blocks_on_page(0)[0].id;
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid, &mut app.catalog);
        app.editor
            .handle_text_insert("修改未保存", 1.0, &mut app.catalog);
        assert_eq!(
            app.evaluate_close_request(false),
            CloseDecision::PromptUnsavedChanges
        );

        // Committed dirty revision -> must also block close and prompt!
        app.editor
            .commit_to_document(app.session.as_mut().unwrap());
        assert!(app.session.as_ref().unwrap().is_dirty());
        assert_eq!(
            app.evaluate_close_request(false),
            CloseDecision::PromptUnsavedChanges
        );
    }

    #[test]
    fn test_sample_electronic_and_scanned_pdfs_open_and_edit_end_to_end() {
        let mut app = PdfEditorApp::new_headless();

        // 1. Electronic contract sample -> open -> edit paragraph -> materialize -> validate & verify roundtrip
        let elec_bytes = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        assert!(validate_pdf_bytes(&elec_bytes).is_ok());
        app.open_pdf_bytes("电子合同示例.pdf".into(), None, elec_bytes, None)
            .unwrap();
        assert!(app.page_count >= 1);
        let blocks = app.session.as_ref().unwrap().blocks_on_page(0);
        assert!(
            !blocks.is_empty(),
            "Electronic sample must expose editable native blocks"
        );
        let bid = blocks[0].id;
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid, &mut app.catalog);
        app.editor
            .handle_text_insert("（修订后二十四个月）", 1.0, &mut app.catalog);
        let rev = app
            .editor
            .commit_to_document(app.session.as_mut().unwrap())
            .expect("should commit revision");
        let saved_elec =
            materialize_revision(app.session.as_ref().unwrap(), rev, &mut app.catalog, None)
                .unwrap();
        assert!(validate_pdf_bytes(&saved_elec).is_ok());
        let doc = lopdf::Document::load_mem(&saved_elec).unwrap();
        let ip = interpret_page(&doc, 0).unwrap();
        let full_txt: String = ip.glyphs.iter().map(|g| g.unicode.as_str()).collect();
        assert!(full_txt.contains("修订后二十四个月"));

        // 2. Scanned agreement sample -> open -> run offline pure-Rust OCR -> edit scan block -> materialize & validate
        let scan_bytes = crate::samples::generate_scanned_agreement_sample(&mut app.catalog);
        assert!(validate_pdf_bytes(&scan_bytes).is_ok());
        app.open_pdf_bytes("扫描协议示例.pdf".into(), None, scan_bytes.clone(), None)
            .unwrap();
        let models_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("assets")
            .join("models");
        let ocr = TractPaddleOcr::from_model_dir(&models_dir).unwrap();
        let bmp =
            pdf_core::rendering::PageRenderer::render_full_page_pdf_bytes(&scan_bytes, 0, 180.0)
                .unwrap();
        let (ocr_boxes, _) = ocr.detect_and_recognize(&bmp.to_rgb_image()).unwrap();
        assert!(
            !ocr_boxes.is_empty(),
            "Scanned sample must be recognizable by offline PP-OCRv4"
        );

        // Insert/populate detected scan block and edit it
        let scan_rect = pdf_core::geometry::RectPt::new(60.0, 120.0, 460.0, 165.0);
        let geom = pdf_core::geometry::ParagraphGeometry::from_page_rect(scan_rect);
        let content = BlockContent::Text {
            spans: vec![RichSpan {
                text: "扫描件原地修订条款已生效".to_string(),
                font_family: "SimSun".to_string(),
                font_size_pt: 14.0,
                color: ColorRgba::rgb(35, 35, 40),
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.3,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let (_, scan_rev) = app.session.as_mut().unwrap().insert_new_block(
            0,
            pdf_core::document::BlockEngineKind::ScannedImage,
            content,
            geom,
        );
        let saved_scan =
            materialize_revision(app.session.as_ref().unwrap(), scan_rev, &mut app.catalog, None)
                .unwrap();
        assert!(validate_pdf_bytes(&saved_scan).is_ok());
    }
}
