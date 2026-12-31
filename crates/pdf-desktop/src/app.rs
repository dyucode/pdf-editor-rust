use std::collections::HashSet;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use eframe::egui;
use lopdf::Document;
use pdf_core::content::interpreter::extract_page_box_spec;
use pdf_core::content::LayoutGranularity;
use pdf_core::document::{
    BlockEngineKind, BlockId, DocumentId, DocumentSession, RevisionId, ScanRepairParams,
    SynthesizedScanPatch,
};
use pdf_core::export::{
    atomic_write_bytes_to_path, pdf_has_digital_signature, FileFingerprint, SaveCoordinator,
    SaveOutcome,
};
use pdf_core::geometry::{PageBoxSpec, PageRotation, RectPt};
use pdf_core::rendering::{open_pdf_session, MemoryBudgetCache, PageRenderer, RgbaBitmap};
use pdf_core::typography::FontCatalog;
use pdf_core::PdfCoreError;

use crate::ai_font_synth::{
    prepare_synthesis_request_from_session, synthesize_with_config, AiFontProviderConfig,
    AiFontProviderKind,
};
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

const GPU_PAGE_CACHE_CAP_BYTES: usize = 128 * 1024 * 1024;
const GPU_THUMB_CACHE_CAP_BYTES: usize = 32 * 1024 * 1024;
const GPU_ORIG_CACHE_CAP_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    AllowImmediateClose,
    PromptUnsavedChanges,
    WaitInflightSave,
}

#[derive(Debug, Clone)]
pub enum PendingOpenRequest {
    PickFileDialog,
    DiskPath(PathBuf),
    MemoryBytes {
        display_name: String,
        path: Option<PathBuf>,
        bytes: Vec<u8>,
    },
    BuiltinElectronicSample,
    BuiltinScannedSample,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenDisposition {
    Opened,
    DeferredPendingUnsavedConfirmation,
}

fn cmd_key_prefix() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl+"
    }
}

fn cmd_shift_prefix() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘⇧"
    } else {
        "Ctrl+Shift+"
    }
}

fn redo_shortcut_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘⇧Z"
    } else {
        "Ctrl+Y / Ctrl+Shift+Z"
    }
}

const MAX_CACHED_PAGE_ATLASES: usize = 4;

enum AsyncSaveMessage {
    Completed {
        doc_id: DocumentId,
        request_seq: u64,
        expected_revision: RevisionId,
        path: PathBuf,
        result: Result<SaveOutcome, String>,
        durable_fallback: Option<SaveOutcome>,
        close_after: bool,
        open_after: Option<PendingOpenRequest>,
    },
}

enum AsyncPngExportMessage {
    Completed {
        path: PathBuf,
        result: Result<(), String>,
    },
}

enum AsyncAiSynthMessage {
    Completed {
        doc_id: DocumentId,
        request_gen: u64,
        expected_revision: RevisionId,
        expected_block_version: u64,
        expected_editor_mutation: u64,
        block_id: BlockId,
        expected_plain_text: String,
        result: Result<SynthesizedScanPatch, String>,
    },
}

#[derive(Clone)]
struct SignatureConfirmState {
    dest: PathBuf,
    doc_id: DocumentId,
    close_after: bool,
    open_after: Option<PendingOpenRequest>,
}

struct PasswordModalState {
    display_name: String,
    path: Option<PathBuf>,
    initial_fingerprint: Option<FileFingerprint>,
    raw_bytes: Vec<u8>,
    password_input: String,
    error_msg: Option<String>,
}

#[derive(Clone, Copy)]
pub struct CleanSurfaceIdentity {
    pub block_id: BlockId,
    pub revision: RevisionId,
    pub dpi_milli: u32,
    pub scan_params_hash: u64,
}

pub fn hash_scan_repair_params(p: &ScanRepairParams) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    p.mask_dilation_px.hash(&mut h);
    p.protect_lines.hash(&mut h);
    p.grain_seed.hash(&mut h);
    h.finish()
}

fn paths_refer_to_same_destination(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    #[cfg(windows)]
    {
        let na = a.to_string_lossy().replace('/', "\\");
        let nb = b.to_string_lossy().replace('/', "\\");
        na.trim_end_matches('\\')
            .eq_ignore_ascii_case(nb.trim_end_matches('\\'))
    }
    #[cfg(not(windows))]
    {
        false
    }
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
    pub confirmed_decrypted_overwrite: bool,
    pub confirmed_signature_overwrite: bool,
    durable_overwrite_confirmed: bool,
    pub page_count: u32,
    pub current_page: u32,
    pub page_specs: Vec<PageBoxSpec>,

    pub viewport: ViewportState,
    pub last_canvas_size: egui::Vec2,
    pub last_pixels_per_point: f32,
    pub last_max_texture_side: u32,
    pub compare_toggle_latched: bool,
    pub editor: ParagraphEditingSession,
    pub canvas_state: CanvasUiState,
    pub catalog: FontCatalog,
    pub available_families: Vec<(String, String, bool)>,

    pub save_coordinator: Arc<SaveCoordinator>,
    latest_applied_save_seq: u64,
    editor_interaction_token: u64,
    save_tx: Sender<AsyncSaveMessage>,
    save_rx: Receiver<AsyncSaveMessage>,
    png_tx: Sender<AsyncPngExportMessage>,
    png_rx: Receiver<AsyncPngExportMessage>,
    pub inflight_png_exports: Arc<AtomicUsize>,
    ai_tx: Sender<AsyncAiSynthMessage>,
    ai_rx: Receiver<AsyncAiSynthMessage>,
    pub inflight_ai_synth: Arc<AtomicUsize>,
    ai_synth_generation: u64,
    cached_page_glyph_atlases: Vec<((DocumentId, u32, u64), pdf_core::scan::PageGlyphAtlas)>,
    requested_page_atlases: HashSet<(DocumentId, u32, u64)>,
    failed_page_atlases: HashSet<(DocumentId, u32, u64)>,

    scheduler: Option<PriorityScheduler>,
    generation: u64,
    failed_render_keys: HashSet<JobKey>,
    page_textures: MemoryBudgetCache<(u32, RevisionId, u32), egui::TextureHandle>,
    requested_page_renders: HashSet<(u32, RevisionId, u32)>,
    original_textures: MemoryBudgetCache<u32, egui::TextureHandle>,
    requested_originals: HashSet<u32>,
    thumbnail_textures: MemoryBudgetCache<(u32, RevisionId), egui::TextureHandle>,
    requested_thumbnails: HashSet<(u32, RevisionId)>,
    /// B7 + R2-M1: Pinned clean surface for `editor.active_block` including DPI & scan-parameter identity!
    active_clean_surface: Option<(CleanSurfaceIdentity, egui::TextureHandle)>,
    /// Separate hover prewarm slot!
    prewarmed_clean_surface: Option<(CleanSurfaceIdentity, egui::TextureHandle)>,
    ocr_completed_pages: HashSet<u32>,
    ocr_inflight_pages: HashSet<u32>,
    inflight_region_jobs: HashSet<JobKey>,

    status_banner: Option<String>,
    password_modal: Option<PasswordModalState>,
    show_close_modal: bool,
    pending_open_modal: Option<PendingOpenRequest>,
    show_signature_confirm_modal: Option<SignatureConfirmState>,
    show_unencrypted_overwrite_modal: Option<SignatureConfirmState>,
    pub show_ai_settings_modal: bool,
    ai_settings_draft: Option<AiFontProviderConfig>,
    allow_verified_close: bool,
}

impl PdfEditorApp {
    pub fn new_headless() -> Self {
        let assets = resolve_app_assets();
        let catalog = FontCatalog::load_essential_system_fonts(assets.fonts_dir.as_deref());
        let available_families = catalog.list_unique_families();
        let (save_tx, save_rx) = mpsc::channel();
        let (png_tx, png_rx) = mpsc::channel();
        let (ai_tx, ai_rx) = mpsc::channel();
        let prefs = UserPreferences::default();
        let extra_fonts_dir = assets.fonts_dir.clone();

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
            confirmed_decrypted_overwrite: false,
            confirmed_signature_overwrite: false,
            durable_overwrite_confirmed: false,
            page_count: 0,
            current_page: 0,
            page_specs: Vec::new(),
            viewport: ViewportState::default(),
            last_canvas_size: egui::vec2(1160.0, 800.0),
            last_pixels_per_point: 1.25,
            last_max_texture_side: 8192,
            compare_toggle_latched: false,
            editor: ParagraphEditingSession::default(),
            canvas_state: CanvasUiState::default(),
            catalog,
            available_families,
            save_coordinator: Arc::new(SaveCoordinator::with_extra_fonts_dir(extra_fonts_dir)),
            latest_applied_save_seq: 0,
            editor_interaction_token: 1,
            save_tx,
            save_rx,
            png_tx,
            png_rx,
            inflight_png_exports: Arc::new(AtomicUsize::new(0)),
            ai_tx,
            ai_rx,
            inflight_ai_synth: Arc::new(AtomicUsize::new(0)),
            ai_synth_generation: 0,
            cached_page_glyph_atlases: Vec::new(),
            requested_page_atlases: HashSet::new(),
            failed_page_atlases: HashSet::new(),
            scheduler: None,
            generation: 1,
            failed_render_keys: HashSet::new(),
            page_textures: MemoryBudgetCache::new(GPU_PAGE_CACHE_CAP_BYTES),
            requested_page_renders: HashSet::new(),
            original_textures: MemoryBudgetCache::new(GPU_ORIG_CACHE_CAP_BYTES),
            requested_originals: HashSet::new(),
            thumbnail_textures: MemoryBudgetCache::new(GPU_THUMB_CACHE_CAP_BYTES),
            requested_thumbnails: HashSet::new(),
            active_clean_surface: None,
            prewarmed_clean_surface: None,
            ocr_completed_pages: HashSet::new(),
            ocr_inflight_pages: HashSet::new(),
            inflight_region_jobs: HashSet::new(),
            status_banner: None,
            password_modal: None,
            show_close_modal: false,
            pending_open_modal: None,
            show_signature_confirm_modal: None,
            show_unencrypted_overwrite_modal: None,
            show_ai_settings_modal: false,
            ai_settings_draft: None,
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
        if app.assets.models_dir.is_none() {
            app.status_banner = Some(
                "提示：未检测到 assets/models 离线 PP-OCRv4 模型，电子矢量编辑与框选擦除仍可正常使用".into(),
            );
        }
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

    /// B6: Routes any user-triggered document open/replace action through an unsaved-work confirmation check!
    pub fn request_open_document(&mut self, req: PendingOpenRequest) -> OpenDisposition {
        if self.save_coordinator.has_inflight_saves() || self.has_unsaved_changes() {
            self.pending_open_modal = Some(req);
            return OpenDisposition::DeferredPendingUnsavedConfirmation;
        }
        self.execute_open_request_now(req);
        OpenDisposition::Opened
    }

    fn execute_open_request_now(&mut self, req: PendingOpenRequest) {
        match req {
            PendingOpenRequest::PickFileDialog => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("打开 PDF 文件")
                    .add_filter("PDF 文档 (*.pdf)", &["pdf"])
                    .pick_file()
                {
                    if let Err(err) = self.open_pdf_from_disk(&path) {
                        self.status_banner = Some(format!("⚠ {err}"));
                    }
                }
            }
            PendingOpenRequest::DiskPath(path) => {
                if let Err(err) = self.open_pdf_from_disk(&path) {
                    if !path.exists() {
                        self.prefs.recent_files.retain(|r| r.path != path);
                        save_user_preferences(&self.prefs);
                        self.status_banner = Some(format!(
                            "⚠ 文件不存在或已被移动，已从最近列表移除：{}",
                            path.display()
                        ));
                    } else {
                        self.status_banner = Some(format!("⚠ {err}"));
                    }
                }
            }
            PendingOpenRequest::MemoryBytes {
                display_name,
                path,
                bytes,
            } => {
                let _ = self.open_pdf_bytes(display_name, path, bytes, None);
            }
            PendingOpenRequest::BuiltinElectronicSample => {
                let bytes = generate_electronic_contract_sample(&mut self.catalog);
                let _ = self.open_pdf_bytes(
                    "技术服务与软件定制合同（示例）.pdf".into(),
                    None,
                    bytes,
                    None,
                );
            }
            PendingOpenRequest::BuiltinScannedSample => {
                let bytes = generate_scanned_agreement_sample(&mut self.catalog);
                let _ = self.open_pdf_bytes(
                    "房屋租赁补充协议（扫描示例）.pdf".into(),
                    None,
                    bytes,
                    None,
                );
            }
        }
    }

    pub fn open_pdf_from_disk(&mut self, path: &Path) -> Result<(), String> {
        // R2-M4: Capture `FileFingerprint` from the exact opened file descriptor BEFORE reading bytes
        // so password retries never race against external modifications while the dialog is open!
        let mut file =
            fs::File::open(path).map_err(|e| format!("无法读取文件 {}: {e}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("无法读取文件元数据 {}: {e}", path.display()))?;
        let initial_fp = FileFingerprint {
            len: meta.len(),
            modified: meta.modified().ok(),
        };
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        std::io::Read::read_to_end(&mut file, &mut bytes)
            .map_err(|e| format!("无法读取文件 {}: {e}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("文档.pdf")
            .to_string();
        self.open_pdf_bytes_with_baseline(
            name,
            Some(path.to_path_buf()),
            bytes,
            None,
            Some(initial_fp),
        )
    }

    pub fn open_pdf_bytes(
        &mut self,
        display_name: String,
        path: Option<PathBuf>,
        bytes: Vec<u8>,
        password: Option<&str>,
    ) -> Result<(), String> {
        let initial_fp = path.as_deref().and_then(FileFingerprint::from_path);
        self.open_pdf_bytes_with_baseline(display_name, path, bytes, password, initial_fp)
    }

    pub fn open_pdf_bytes_with_baseline(
        &mut self,
        display_name: String,
        path: Option<PathBuf>,
        bytes: Vec<u8>,
        password: Option<&str>,
        initial_fingerprint: Option<FileFingerprint>,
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
                self.active_clean_surface = None;
                self.prewarmed_clean_surface = None;
                self.ocr_completed_pages.clear();
                self.ocr_inflight_pages.clear();
                self.inflight_region_jobs.clear();
                self.cached_page_glyph_atlases.clear();
                self.requested_page_atlases.clear();
                self.failed_page_atlases.clear();
                self.failed_render_keys.clear();
                self.generation += 1;
                self.editor_interaction_token = self.editor_interaction_token.wrapping_add(1);

                self.file_baseline = initial_fingerprint
                    .or_else(|| path.as_deref().and_then(FileFingerprint::from_path));
                if let Some(p) = &path {
                    self.prefs.record_opened_path(p);
                    save_user_preferences(&self.prefs);
                }

                self.document_title = display_name;
                self.current_file_path = path;
                self.has_digital_signature = signed;
                self.was_auto_unlocked = unlocked;
                self.confirmed_decrypted_overwrite = false;
                self.confirmed_signature_overwrite = false;
                self.durable_overwrite_confirmed = false;
                self.page_count = pages;
                self.current_page = 0;
                self.page_specs = specs;
                self.viewport = ViewportState::default();
                self.compare_toggle_latched = false;
                self.session = Some(sess);
                self.password_modal = None;

                self.status_banner = if unlocked {
                    Some("已自动解除文档加密/编辑限制，覆盖保存前将询问确认（或可另存为新文件）".into())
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
                    initial_fingerprint,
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
        self.viewport.comparing_original = comparing;
        if comparing {
            self.request_original_page_render(self.current_page);
        }
    }

    pub fn has_unsaved_changes(&self) -> bool {
        let Some(sess) = &self.session else {
            return false;
        };
        sess.is_dirty() || self.editor.has_uncommitted_mutation(sess)
    }

    pub fn has_blocking_modal(&self) -> bool {
        self.password_modal.is_some()
            || self.pending_open_modal.is_some()
            || self.show_close_modal
            || self.show_signature_confirm_modal.is_some()
            || self.show_unencrypted_overwrite_modal.is_some()
            || self.show_ai_settings_modal
    }

    pub fn requires_unencrypted_overwrite_confirmation(&self, dest: &Path) -> bool {
        self.was_auto_unlocked
            && !self.confirmed_decrypted_overwrite
            && self
                .current_file_path
                .as_deref()
                .is_some_and(|cur| paths_refer_to_same_destination(cur, dest))
    }

    pub fn requires_signature_overwrite_confirmation(&self, dest: &Path) -> bool {
        self.has_digital_signature
            && !self.confirmed_signature_overwrite
            && self
                .current_file_path
                .as_deref()
                .is_some_and(|cur| paths_refer_to_same_destination(cur, dest))
    }

    fn expected_scan_params_hash_for_block(&self, block_id: BlockId) -> u64 {
        if self.editor.active_block == Some(block_id) {
            if self.editor.engine == BlockEngineKind::ScannedImage {
                return hash_scan_repair_params(&self.editor.draft_scan_params);
            }
            return 0;
        }
        if let Some(blk) = self.session.as_ref().and_then(|s| s.block(block_id)) {
            if blk.engine == BlockEngineKind::ScannedImage {
                return hash_scan_repair_params(&blk.scan_params);
            }
        }
        0
    }

    pub fn store_clean_surface_texture_checked(
        &mut self,
        block_id: BlockId,
        revision: RevisionId,
        dpi_milli: u32,
        scan_params_hash: u64,
        tex: egui::TextureHandle,
    ) {
        let Some(sess) = &self.session else {
            return;
        };
        if sess.current_revision() != revision {
            return;
        }
        let expected_hash = self.expected_scan_params_hash_for_block(block_id);
        if scan_params_hash != expected_hash {
            return;
        }
        if let Some((existing, _)) = &self.active_clean_surface {
            let target_dpi = self.current_dpi_bucket(self.last_pixels_per_point);
            if self.editor.active_block == Some(block_id)
                && existing.block_id == block_id
                && existing.revision == revision
                && existing.scan_params_hash == expected_hash
                && existing.dpi_milli == target_dpi
                && dpi_milli != target_dpi
            {
                return;
            }
        }
        let id = CleanSurfaceIdentity {
            block_id,
            revision,
            dpi_milli,
            scan_params_hash,
        };
        if self.editor.active_block == Some(block_id) {
            self.active_clean_surface = Some((id, tex));
            self.editor.notify_clean_surface_ready(block_id);
        } else {
            self.prewarmed_clean_surface = Some((id, tex));
        }
    }

    pub fn step_zoom_in(&mut self) {
        let (pw, ph) = self
            .page_specs
            .get(self.current_page as usize)
            .copied()
            .map(ViewportState::display_dimensions_pt)
            .unwrap_or((595.0, 842.0));
        let nz = (self.viewport.zoom * 1.18).clamp(0.05, 4.0);
        self.viewport
            .set_zoom_around_center(nz, self.last_canvas_size, pw, ph);
        self.schedule_visible_page_jobs();
    }

    pub fn step_zoom_out(&mut self) {
        let (pw, ph) = self
            .page_specs
            .get(self.current_page as usize)
            .copied()
            .map(ViewportState::display_dimensions_pt)
            .unwrap_or((595.0, 842.0));
        let nz = (self.viewport.zoom / 1.18).clamp(0.05, 4.0);
        self.viewport
            .set_zoom_around_center(nz, self.last_canvas_size, pw, ph);
        self.schedule_visible_page_jobs();
    }

    pub fn format_top_bar_title(&self) -> String {
        if self.session.is_some() {
            // R2-U3: Truncate filename independently so `[已解密]` and `•` indicators never vanish!
            let base = ellipsize_chars(&self.document_title, 28);
            let dirty_dot = if self.has_unsaved_changes() { "  •" } else { "" };
            let unlock_tag = if self.was_auto_unlocked { "  [已解密]" } else { "" };
            format!("{base}{unlock_tag}{dirty_dot}")
        } else {
            "PDF 编辑器 · 纯本地双引擎".to_string()
        }
    }

    pub fn has_inflight_png_exports(&self) -> bool {
        self.inflight_png_exports.load(Ordering::SeqCst) > 0
    }

    pub fn handle_dropped_file_path(&mut self, path: PathBuf) {
        if self.has_blocking_modal() {
            return;
        }
        self.request_open_document(PendingOpenRequest::DiskPath(path));
    }

    pub fn submit_password_modal(&mut self) -> Result<(), String> {
        let Some(pw_state) = self.password_modal.take() else {
            return Ok(());
        };
        self.open_pdf_bytes_with_baseline(
            pw_state.display_name,
            pw_state.path,
            pw_state.raw_bytes,
            Some(&pw_state.password_input),
            pw_state.initial_fingerprint,
        )
    }

    pub fn evaluate_close_request(&mut self, simulated_inflight_save: bool) -> CloseDecision {
        // M3: Always protect in-flight saves, PNG exports & region mutations BEFORE honoring `allow_verified_close`!
        if simulated_inflight_save
            || self.save_coordinator.has_inflight_saves()
            || self.has_inflight_png_exports()
            || !self.inflight_region_jobs.is_empty()
        {
            return CloseDecision::WaitInflightSave;
        }
        if self.allow_verified_close {
            return CloseDecision::AllowImmediateClose;
        }
        if self.has_unsaved_changes() {
            self.show_close_modal = true;
            return CloseDecision::PromptUnsavedChanges;
        }
        CloseDecision::AllowImmediateClose
    }

    /// B7 helper: Accepts a completed clean surface bitmap and stores it in `active_clean_surface`
    /// if it matches `editor.active_block`, OR in `prewarmed_clean_surface` if it was a hover prewarm!
    pub fn store_clean_surface_texture(
        &mut self,
        block_id: BlockId,
        revision: RevisionId,
        tex: egui::TextureHandle,
    ) {
        let expected_hash = self.expected_scan_params_hash_for_block(block_id);
        let dpi_milli = self.current_dpi_bucket(self.last_pixels_per_point);
        self.store_clean_surface_texture_checked(block_id, revision, dpi_milli, expected_hash, tex);
    }

    pub fn has_pinned_clean_surface_for_active_block(&self) -> bool {
        let (Some(sess), Some(active_id)) = (&self.session, self.editor.active_block) else {
            return false;
        };
        let rev = sess.current_revision();
        let expected_hash = self.expected_scan_params_hash_for_block(active_id);
        self.active_clean_surface.as_ref().is_some_and(|(id, _)| {
            id.block_id == active_id && id.revision == rev && id.scan_params_hash == expected_hash
        }) || self
            .prewarmed_clean_surface
            .as_ref()
            .is_some_and(|(id, _)| {
                id.block_id == active_id
                    && id.revision == rev
                    && id.scan_params_hash == expected_hash
            })
    }

    fn clear_job_tracking_keys(&mut self, keys: impl IntoIterator<Item = JobKey>) {
        for k in keys {
            match k.kind {
                JobKind::ThumbnailRender { .. } => {
                    self.requested_thumbnails.remove(&(k.page_index, k.revision));
                }
                JobKind::FullPageRender {
                    dpi_milli,
                    original: false,
                } => {
                    self.requested_page_renders
                        .remove(&(k.page_index, k.revision, dpi_milli));
                }
                JobKind::FullPageRender {
                    original: true, ..
                } => {
                    self.requested_originals.remove(&k.page_index);
                }
                JobKind::PageOcr => {
                    self.ocr_inflight_pages.remove(&k.page_index);
                }
                JobKind::PageGlyphAtlas { atlas_gen } => {
                    self.requested_page_atlases
                        .remove(&(k.doc_id, k.page_index, atlas_gen));
                }
                JobKind::RegionOcr { .. } => {
                    self.inflight_region_jobs.remove(&k);
                }
                _ => {}
            }
        }
    }

    fn enqueue_scheduled_job(&mut self, job: ScheduledJob) {
        if let Some(sched) = &self.scheduler {
            let evicted = sched.enqueue(job);
            self.clear_job_tracking_keys(evicted);
        }
    }

    fn active_view_identity(&self) -> Option<ActiveViewIdentity> {
        let sess = self.session.as_ref()?;
        Some(ActiveViewIdentity {
            doc_id: sess.doc_id,
            revision: sess.current_revision(),
            min_generation: self.generation,
        })
    }

    /// R2-M11 & M7: Computes DPI (in milli-DPI) for `page` guaranteed not to exceed `max_rgba_bytes`
    /// OR the GPU's single-axis `last_max_texture_side` limit (prevents oversized uploads on long narrow pages!).
    fn safe_dpi_milli_for_page(&self, page: u32, desired_dpi: f64, max_rgba_bytes: usize) -> u32 {
        let (pw, ph) = self
            .page_specs
            .get(page as usize)
            .copied()
            .map(|s| {
                let (w, h) = ViewportState::display_dimensions_pt(s);
                (w.max(1.0), h.max(1.0))
            })
            .unwrap_or((595.0, 842.0));
        let max_pixels = (max_rgba_bytes / 4).max(1) as f64;
        let max_area_dpi = (72.0 * (max_pixels / (pw * ph)).sqrt()).max(1.0);
        let max_side = self.last_max_texture_side.clamp(256, 16_384) as f64;
        let max_side_dpi = (72.0 * max_side / pw.max(ph)).max(1.0);
        let max_safe_dpi = max_area_dpi.min(max_side_dpi);
        ((desired_dpi.min(max_safe_dpi) * 1000.0).floor() as u32).max(1_000)
    }

    fn current_dpi_bucket(&self, ppp: f32) -> u32 {
        let raw_dpi = (72.0 * self.viewport.zoom * ppp as f64).clamp(72.0, 288.0);
        let stepped = ((raw_dpi / 24.0).round() * 24.0).clamp(72.0, 288.0);
        self.safe_dpi_milli_for_page(self.current_page, stepped, 28 * 1024 * 1024)
    }

    fn schedule_visible_page_jobs(&mut self) {
        let Some(sess) = self.session.clone() else {
            return;
        };
        if self.scheduler.is_none() {
            return;
        }
        let rev = sess.current_revision();
        let page = self.current_page;
        let dpi_milli = self.current_dpi_bucket(self.last_pixels_per_point);

        if self.requested_page_renders.insert((page, rev, dpi_milli)) {
            self.enqueue_scheduled_job(ScheduledJob {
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

        if !self.ocr_completed_pages.contains(&page) && self.ocr_inflight_pages.insert(page) {
            self.enqueue_scheduled_job(ScheduledJob {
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

        // M11: Schedule bounded window of thumbnails around `current_page` (fits comfortably inside 32-slot P4 queue!)
        let start_p = page.saturating_sub(8);
        let end_p = (page + 15).min(self.page_count.saturating_sub(1));
        for p in start_p..=end_p {
            if self.page_count == 0 {
                break;
            }
            if self.thumbnail_textures.get(&(p, rev)).is_none()
                && self.requested_thumbnails.insert((p, rev))
            {
                let thumb_dpi_milli = self.safe_dpi_milli_for_page(p, 36.0, 2 * 1024 * 1024);
                self.enqueue_scheduled_job(ScheduledJob {
                    priority: JobPriority::P4Thumbnail,
                    key: JobKey {
                        doc_id: sess.doc_id,
                        revision: rev,
                        page_index: p,
                        generation: self.generation,
                        kind: JobKind::ThumbnailRender {
                            dpi_milli: thumb_dpi_milli,
                        },
                    },
                    request: WorkerRequest::FullPageRender {
                        session: sess.clone(),
                        dpi: thumb_dpi_milli as f32 / 1000.0,
                        original: false,
                    },
                });
            }
        }
    }

    fn request_clean_surface(&mut self, block_id: BlockId, is_hover_prewarm: bool, ppp: f32) {
        self.request_clean_surface_with_params(
            block_id,
            self.current_page,
            is_hover_prewarm,
            ppp,
            None,
        );
    }

    pub fn compute_clean_surface_scan_hash(
        &self,
        block_id: BlockId,
        scan_params_override: Option<ScanRepairParams>,
    ) -> (Option<ScanRepairParams>, u64) {
        let is_scan_block = if self.editor.active_block == Some(block_id) {
            self.editor.engine == BlockEngineKind::ScannedImage
        } else {
            self.session
                .as_ref()
                .and_then(|s| s.block(block_id))
                .is_some_and(|b| b.engine == BlockEngineKind::ScannedImage)
        };
        let effective_scan_params = if is_scan_block {
            scan_params_override.or_else(|| {
                if self.editor.active_block == Some(block_id) {
                    Some(self.editor.draft_scan_params)
                } else {
                    self.session
                        .as_ref()
                        .and_then(|s| s.block(block_id))
                        .map(|b| b.scan_params)
                }
            })
        } else {
            None
        };
        let hash = effective_scan_params
            .as_ref()
            .map(hash_scan_repair_params)
            .unwrap_or(0);
        (effective_scan_params, hash)
    }

    fn request_clean_surface_with_params(
        &mut self,
        block_id: BlockId,
        page_index: u32,
        is_hover_prewarm: bool,
        ppp: f32,
        scan_params_override: Option<ScanRepairParams>,
    ) {
        // N2: Borrow `self.session.as_ref()` during cache checks; clone ONLY when enqueuing!
        let (doc_id, rev) = {
            let Some(sess) = self.session.as_ref() else {
                return;
            };
            (sess.doc_id, sess.current_revision())
        };
        let dpi_milli = self.current_dpi_bucket(ppp);

        // R3-M1: Only ScannedImage blocks carry a non-zero `scan_params_hash`; NativeVector blocks ALWAYS hash to 0!
        let (effective_scan_params, scan_params_hash) =
            self.compute_clean_surface_scan_hash(block_id, scan_params_override);

        if !is_hover_prewarm {
            if self.active_clean_surface.as_ref().is_some_and(|(id, _)| {
                id.block_id == block_id
                    && id.revision == rev
                    && id.dpi_milli == dpi_milli
                    && id.scan_params_hash == scan_params_hash
            }) {
                self.editor.notify_clean_surface_ready(block_id);
                return;
            }
            if self
                .prewarmed_clean_surface
                .as_ref()
                .is_some_and(|(id, _)| {
                    id.block_id == block_id
                        && id.revision == rev
                        && id.scan_params_hash == scan_params_hash
                })
            {
                if let Some((id, tex)) = self.prewarmed_clean_surface.take() {
                    let exact_dpi = id.dpi_milli == dpi_milli;
                    self.active_clean_surface = Some((id, tex));
                    self.editor.notify_clean_surface_ready(block_id);
                    if exact_dpi {
                        return;
                    }
                }
            }
        } else if self
            .prewarmed_clean_surface
            .as_ref()
            .is_some_and(|(id, _)| {
                id.block_id == block_id
                    && id.revision == rev
                    && id.dpi_milli == dpi_milli
                    && id.scan_params_hash == scan_params_hash
            })
        {
            return;
        }

        let key = JobKey {
            doc_id,
            revision: rev,
            page_index,
            generation: self.generation,
            kind: JobKind::CleanEditingSurface {
                block_id,
                dpi_milli,
                scan_params_hash,
            },
        };
        if self.failed_render_keys.contains(&key) {
            return;
        }
        let Some(sess) = self.session.clone() else {
            return;
        };
        let priority = if is_hover_prewarm {
            JobPriority::P1VisiblePageRender
        } else {
            JobPriority::P0ActiveEditCleanSurface
        };
        self.enqueue_scheduled_job(ScheduledJob {
            priority,
            key,
            request: WorkerRequest::CleanEditingSurface {
                session: sess,
                block_id,
                dpi: dpi_milli as f32 / 1000.0,
                scan_params_override: effective_scan_params,
            },
        });
    }

    fn request_original_page_render(&mut self, page: u32) {
        let Some(sess) = self.session.clone() else {
            return;
        };
        if !self.requested_originals.insert(page) {
            return;
        }
        let raw_dpi = (72.0 * self.viewport.zoom * self.last_pixels_per_point as f64).clamp(72.0, 288.0);
        let stepped = ((raw_dpi / 24.0).round() * 24.0).clamp(72.0, 288.0);
        let dpi_milli = self.safe_dpi_milli_for_page(page, stepped, 28 * 1024 * 1024);
        self.enqueue_scheduled_job(ScheduledJob {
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
                session: sess,
                dpi: dpi_milli as f32 / 1000.0,
                original: true,
            },
        });
    }

    fn request_region_repair(&mut self, page_rect: RectPt, erase_only: bool) {
        let Some(sess) = self.session.clone() else {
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

        let session_token = self.editor_interaction_token;
        let region_key = JobKey {
            doc_id: sess.doc_id,
            revision: sess.current_revision(),
            page_index: self.current_page,
            generation: self.generation,
            kind: JobKind::RegionOcr {
                region_hash,
                session_token,
            },
        };
        self.inflight_region_jobs.insert(region_key);
        self.enqueue_scheduled_job(ScheduledJob {
            priority: JobPriority::P0ActiveEditCleanSurface,
            key: region_key,
            request: WorkerRequest::RegionOcr {
                session: sess,
                region_page_rect: page_rect,
                erase_only,
                session_token,
            },
        });
    }

    fn poll_worker_results(&mut self, ctx: &egui::Context) {
        while let Ok(ai_msg) = self.ai_rx.try_recv() {
            match ai_msg {
                AsyncAiSynthMessage::Completed {
                    doc_id,
                    request_gen,
                    expected_revision,
                    expected_block_version,
                    expected_editor_mutation,
                    block_id,
                    expected_plain_text,
                    result,
                } => {
                    let same_doc = self
                        .session
                        .as_ref()
                        .is_some_and(|s| s.doc_id == doc_id);
                    let rev_and_block_match = self.session.as_ref().is_some_and(|s| {
                        s.doc_id == doc_id
                            && s.current_revision() == expected_revision
                            && s.block(block_id).is_some_and(|b| {
                                b.version == expected_block_version
                                    && b.current.plain_text() == expected_plain_text
                            })
                            && self.editor.mutation_counter == expected_editor_mutation
                            && (self.editor.active_block != Some(block_id)
                                || (!self.editor.has_uncommitted_mutation(s)
                                    && self.editor.draft_plain_text() == expected_plain_text))
                    });
                    let is_current = request_gen == self.ai_synth_generation && rev_and_block_match;

                    match result {
                        Ok(patch) => {
                            if !is_current {
                                if same_doc {
                                    self.status_banner = Some(
                                        "AI 字体复现已完成，但当前文本或排版已被修改/撤销，已安全忽略旧版贴图结果".into(),
                                    );
                                }
                                continue;
                            }
                            let provider_lbl = patch.provider_label.clone();
                            if let Some(sess) = &mut self.session {
                                sess.commit_block_synthesized_patch(block_id, Some(patch.clone()));
                            }
                            if self.editor.active_block == Some(block_id) {
                                self.editor.apply_incoming_synthesized_patch(patch);
                            }
                            self.on_revision_changed();
                            self.status_banner = Some(format!(
                                "✓ 已通过 {provider_lbl} 复现原扫描件字体风格（按 {}Z 可撤销，再次修改文字将自动恢复普通排版）",
                                cmd_key_prefix()
                            ));
                        }
                        Err(err) => {
                            if is_current {
                                self.status_banner = Some(format!("⚠ AI 字体复现失败：{err}"));
                            }
                        }
                    }
                }
            }
        }

        while let Ok(png_msg) = self.png_rx.try_recv() {
            match png_msg {
                AsyncPngExportMessage::Completed { path, result } => match result {
                    Ok(()) => {
                        self.status_banner =
                            Some(format!("✓ 已导出高清页面图片至 {}", path.display()));
                    }
                    Err(e) => {
                        self.status_banner = Some(format!("⚠ 导出 PNG 失败：{e}"));
                    }
                },
            }
        }

        while let Ok(msg) = self.save_rx.try_recv() {
            match msg {
                AsyncSaveMessage::Completed {
                    doc_id,
                    request_seq,
                    expected_revision,
                    path,
                    result,
                    durable_fallback,
                    close_after,
                    open_after,
                } => match result {
                    Ok(outcome) => {
                        let matches_active_doc = self
                            .session
                            .as_ref()
                            .is_some_and(|s| s.doc_id == doc_id && outcome.doc_id == doc_id);
                        if !matches_active_doc || outcome.request_seq < self.latest_applied_save_seq || outcome.request_seq != request_seq {
                            continue;
                        }
                        self.latest_applied_save_seq = outcome.request_seq;
                        if let Some(sess) = &mut self.session {
                            let overwrote_original = self
                                .current_file_path
                                .as_deref()
                                .is_some_and(|cur| paths_refer_to_same_destination(cur, &path));
                            if overwrote_original {
                                self.durable_overwrite_confirmed = true;
                            } else {
                                // Saving to a new path via Save As produces a clean unencrypted/unsigned copy!
                                self.was_auto_unlocked = false;
                                self.has_digital_signature = false;
                                self.confirmed_decrypted_overwrite = false;
                                self.confirmed_signature_overwrite = false;
                                self.durable_overwrite_confirmed = false;
                            }
                            sess.mark_saved(outcome.saved_revision);
                            self.current_file_path = Some(path.clone());
                            self.file_baseline = Some(outcome.new_fingerprint);
                            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                                self.document_title = name.to_string();
                            }
                            self.prefs.record_opened_path(&path);
                            save_user_preferences(&self.prefs);
                        }
                        self.status_banner = Some(format!(
                            "✓ 已成功保存至 {} ({:.1} KB)",
                            path.display(),
                            outcome.bytes_written as f64 / 1024.0
                        ));

                        // R2-B3 & M3: Only execute deferred open/close continuation if NO newer revision,
                        // draft edit, IME composition, or other in-flight save/PNG export exists!
                        let safe_to_continue = self
                            .session
                            .as_ref()
                            .is_some_and(|s| s.doc_id == doc_id && s.current_revision() == expected_revision)
                            && !self.has_unsaved_changes()
                            && !self.editor.ime.is_composing()
                            && !self.save_coordinator.has_inflight_saves()
                            && !self.has_inflight_png_exports()
                            && self.inflight_region_jobs.is_empty();

                        if let Some(next_open) = open_after {
                            if safe_to_continue {
                                self.execute_open_request_now(next_open);
                            } else {
                                self.pending_open_modal = Some(next_open);
                                self.status_banner = Some(
                                    "保存已完成，但检测到您在保存期间新增了未保存修改，已为您保留当前草稿".into(),
                                );
                            }
                        } else if close_after {
                            if safe_to_continue {
                                self.allow_verified_close = true;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            } else {
                                self.show_close_modal = true;
                            }
                        }
                    }
                    Err(err) => {
                        // R3-M2: If an earlier coalesced revision wrote durably to disk before a later
                        // revision failed, advance saved_revision & file_baseline to match disk truth!
                        if let Some(durable) = durable_fallback {
                            let matches_active = self
                                .session
                                .as_ref()
                                .is_some_and(|s| s.doc_id == doc_id && durable.doc_id == doc_id);
                            if matches_active && durable.request_seq > self.latest_applied_save_seq {
                                self.latest_applied_save_seq = durable.request_seq;
                                if let Some(sess) = &mut self.session {
                                    sess.mark_saved(durable.saved_revision);
                                    self.current_file_path = Some(path.clone());
                                    self.file_baseline = Some(durable.new_fingerprint);
                                }
                            }
                        }
                        if !self.durable_overwrite_confirmed {
                            self.confirmed_decrypted_overwrite = false;
                            self.confirmed_signature_overwrite = false;
                        }
                        self.status_banner = Some(format!("⚠ 保存失败：{err}"));
                        self.show_close_modal = false;
                    }
                },
            }
        }

        let Some(active) = self.active_view_identity() else {
            return;
        };
        let (completed, stale_keys): (Vec<CompletedJob>, Vec<JobKey>) = match &self.scheduler {
            Some(sched) => sched.drain_results(active),
            None => return,
        };
        self.clear_job_tracking_keys(stale_keys);

        for job in completed {
            match (job.key.kind, job.payload) {
                (
                    JobKind::CleanEditingSurface {
                        block_id,
                        dpi_milli,
                        scan_params_hash,
                    },
                    WorkerResultPayload::Bitmap(bmp),
                ) => {
                    let tex = bitmap_to_texture(
                        ctx,
                        &format!(
                            "clean_b{}_r{}_{}",
                            block_id.0, job.key.revision.0, scan_params_hash
                        ),
                        &bmp,
                    );
                    self.store_clean_surface_texture_checked(
                        block_id,
                        job.key.revision,
                        dpi_milli,
                        scan_params_hash,
                        tex,
                    );
                }
                (
                    JobKind::ThumbnailRender { .. },
                    WorkerResultPayload::Bitmap(bmp),
                ) => {
                    self.requested_thumbnails
                        .remove(&(job.key.page_index, job.key.revision));
                    let byte_len = bmp.byte_len();
                    let tex = bitmap_to_texture(
                        ctx,
                        &format!("thumb_p{}_r{}", job.key.page_index, job.key.revision.0),
                        &bmp,
                    );
                    self.thumbnail_textures
                        .insert((job.key.page_index, job.key.revision), tex, byte_len);
                }
                (
                    JobKind::FullPageRender {
                        original: true, ..
                    },
                    WorkerResultPayload::Bitmap(bmp),
                ) => {
                    self.requested_originals.remove(&job.key.page_index);
                    let byte_len = bmp.byte_len();
                    let tex =
                        bitmap_to_texture(ctx, &format!("orig_p{}", job.key.page_index), &bmp);
                    self.original_textures
                        .insert(job.key.page_index, tex, byte_len);
                }
                (
                    JobKind::FullPageRender {
                        dpi_milli,
                        original: false,
                    },
                    WorkerResultPayload::Bitmap(bmp),
                ) => {
                    self.requested_page_renders.remove(&(
                        job.key.page_index,
                        job.key.revision,
                        dpi_milli,
                    ));
                    let byte_len = bmp.byte_len();
                    let tex = bitmap_to_texture(
                        ctx,
                        &format!(
                            "page_p{}_r{}_{}",
                            job.key.page_index, job.key.revision.0, dpi_milli
                        ),
                        &bmp,
                    );
                    self.page_textures.insert(
                        (job.key.page_index, job.key.revision, dpi_milli),
                        tex,
                        byte_len,
                    );
                }
                (JobKind::PageOcr, WorkerResultPayload::OcrBlocks(blocks)) => {
                    self.ocr_inflight_pages.remove(&job.key.page_index);
                    self.ocr_completed_pages.insert(job.key.page_index);
                    let protected = self.editor.active_block;
                    if let Some(sess) = &mut self.session {
                        let count = blocks.len();
                        if count > 0 {
                            sess.populate_detected_scan_blocks(
                                job.key.page_index,
                                blocks,
                                protected,
                            );
                            self.status_banner = Some(format!(
                                "离线 OCR 完成：本页识别出 {count} 处可编辑扫描文字区域（单击即可修改）"
                            ));
                        }
                    }
                }
                (JobKind::PageOcr, WorkerResultPayload::OcrFailed(reason)) => {
                    // N4: Do NOT mark failed page as completed so user can distinguish blank vs error and retry!
                    self.ocr_inflight_pages.remove(&job.key.page_index);
                    self.status_banner = Some(format!(
                        "⚠ 本页自动离线 OCR 失败：{reason}（切页或重开后将自动重试，也可使用框选识别/擦除）"
                    ));
                }
                (JobKind::PageOcr, WorkerResultPayload::OcrUnavailable(reason)) => {
                    self.ocr_inflight_pages.remove(&job.key.page_index);
                    self.ocr_completed_pages.insert(job.key.page_index);
                    self.status_banner = Some(format!(
                        "离线自动 OCR 未启用：{reason}（仍可使用框选智能擦除或编辑矢量文字）"
                    ));
                }
                (
                    JobKind::RegionOcr { .. },
                    WorkerResultPayload::RegionErase { block },
                ) => {
                    self.inflight_region_jobs.remove(&job.key);
                    let inserted = self.session.as_mut().map(|sess| {
                        let (new_id, _) = sess.insert_scan_region_block(block);
                        new_id
                    });
                    if inserted.is_some() {
                        self.active_tool = ActiveTool::Edit;
                        self.on_revision_changed();
                        self.status_banner = Some("✓ 已完成框选区域智能背景擦除".into());
                    }
                }
                (
                    JobKind::RegionOcr { .. },
                    WorkerResultPayload::RegionRecognized {
                        block,
                        session_token,
                    },
                ) => {
                    self.inflight_region_jobs.remove(&job.key);
                    // R2-B5 & M7: Register unedited (`dirty = false`) scan block, and auto-enter editing
                    // ONLY if the user is still on `src_page` with no newer active draft!
                    let src_page = block.source.page_index();
                    let registered_id = self
                        .session
                        .as_mut()
                        .map(|sess| sess.register_unedited_scan_region_block(block));
                    if let Some(new_id) = registered_id {
                        self.active_tool = ActiveTool::Edit;
                        if !self.editor.is_active()
                            && src_page == self.current_page
                            && session_token == self.editor_interaction_token
                        {
                            if let Some(sess) = &self.session {
                                self.editor.begin_editing(sess, new_id, &mut self.catalog);
                            }
                            self.request_clean_surface_with_params(
                                new_id,
                                src_page,
                                false,
                                ctx.pixels_per_point(),
                                None,
                            );
                            self.status_banner = Some("已识别选区文字，可直接输入修改".into());
                        } else {
                            self.status_banner =
                                Some("选区文字识别已完成，保留您当前正在浏览/编辑的状态（单击该选区即可修改）".into());
                        }
                    }
                }
                (
                    JobKind::PageGlyphAtlas { atlas_gen },
                    WorkerResultPayload::PageGlyphAtlas {
                        atlas_gen: got_gen,
                        atlas,
                    },
                ) => {
                    self.requested_page_atlases
                        .remove(&(job.key.doc_id, job.key.page_index, atlas_gen));
                    // R3-N1: Require returned atlas generation to match the session's CURRENT
                    // `ocr_atlas_generation()` so a slow older worker never evicts a newer cached atlas!
                    let is_latest_gen = atlas_gen == got_gen
                        && atlas.generation == atlas_gen
                        && self.session.as_ref().is_some_and(|s| {
                            s.doc_id == job.key.doc_id && s.ocr_atlas_generation() == atlas_gen
                        });
                    if is_latest_gen {
                        let cache_key = (job.key.doc_id, job.key.page_index, atlas_gen);
                        self.cached_page_glyph_atlases.retain(|(k, _)| *k != cache_key);
                        self.cached_page_glyph_atlases.push((cache_key, atlas));
                        while self.cached_page_glyph_atlases.len() > MAX_CACHED_PAGE_ATLASES {
                            // N3: Prefer evicting an off-screen page entry rather than the active page!
                            let evict_idx = self
                                .cached_page_glyph_atlases
                                .iter()
                                .position(|((d, p, _), _)| {
                                    *d != job.key.doc_id || *p != self.current_page
                                })
                                .unwrap_or(0);
                            self.cached_page_glyph_atlases.remove(evict_idx);
                        }
                        if self.editor.is_active() && self.editor.page_index == job.key.page_index {
                            self.editor.invalidate_preview_texture();
                        }
                    }
                }
                (JobKind::RegionOcr { .. }, WorkerResultPayload::RegionOcrFailed(reason)) => {
                    self.inflight_region_jobs.remove(&job.key);
                    self.status_banner = Some(format!("⚠ {reason}"));
                }
                (_, WorkerResultPayload::Error(e)) => {
                    if let JobKind::PageGlyphAtlas { atlas_gen } = job.key.kind {
                        self.requested_page_atlases.remove(&(
                            job.key.doc_id,
                            job.key.page_index,
                            atlas_gen,
                        ));
                        self.failed_page_atlases.insert((
                            job.key.doc_id,
                            job.key.page_index,
                            atlas_gen,
                        ));
                    }
                    self.failed_render_keys.insert(job.key);
                    self.clear_job_tracking_keys(std::iter::once(job.key));
                    self.status_banner = Some(format!("后台任务提示：{e}"));
                }
                _ => {}
            }
        }
    }

    fn on_revision_changed(&mut self) {
        self.ai_synth_generation = self.ai_synth_generation.wrapping_add(1);
        self.active_clean_surface = None;
        self.prewarmed_clean_surface = None;
        self.canvas_state.prewarmed_block = None;
        self.failed_render_keys.clear();
        let pruned = match (self.active_view_identity(), &self.scheduler) {
            (Some(active), Some(sched)) => sched.prune_stale(active),
            _ => Vec::new(),
        };
        self.clear_job_tracking_keys(pruned);
        self.schedule_visible_page_jobs();
        // M8: If an editing session remained active across a background revision change, immediately
        // re-request its clean surface against the new revision!
        if self.editor.is_active() {
            if let Some(aid) = self.editor.active_block {
                let exists = self
                    .session
                    .as_ref()
                    .and_then(|s| s.block(aid))
                    .is_some();
                if exists {
                    let ep = self.editor.page_index;
                    let params = (self.editor.engine == BlockEngineKind::ScannedImage)
                        .then_some(self.editor.draft_scan_params);
                    self.request_clean_surface_with_params(
                        aid,
                        ep,
                        false,
                        self.last_pixels_per_point,
                        params,
                    );
                } else {
                    self.editor.cancel_draft();
                }
            }
        }
    }

    fn commit_active_draft_if_any(&mut self) -> bool {
        if self.editor.ime.is_composing() {
            self.status_banner = Some("请先按空格或回车确认当前输入法候选词后再执行此操作".into());
            return false;
        }
        if self.editor.is_active() {
            if let Some(sess) = &mut self.session {
                if self.editor.commit_to_document(sess).is_some() {
                    self.on_revision_changed();
                }
            }
            self.canvas_state.toolbar_anchor = None;
        }
        true
    }

    fn trigger_save(
        &mut self,
        force_save_as: bool,
        close_after: bool,
        open_after: Option<PendingOpenRequest>,
        ctx: &egui::Context,
    ) {
        // M8: Never wipe unresolved OS IME composition on Ctrl+S!
        if !self.commit_active_draft_if_any() {
            return;
        }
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

        if self.show_signature_confirm_modal.is_some()
            || self.show_unencrypted_overwrite_modal.is_some()
        {
            return;
        }
        // B5 + R2-B2: Chain independent confirmations for encryption removal AND digital signature invalidation!
        if self.requires_unencrypted_overwrite_confirmation(&dest) {
            self.show_unencrypted_overwrite_modal = Some(SignatureConfirmState {
                dest,
                doc_id: sess.doc_id,
                close_after,
                open_after,
            });
            return;
        }
        if self.requires_signature_overwrite_confirmation(&dest) {
            self.show_signature_confirm_modal = Some(SignatureConfirmState {
                dest,
                doc_id: sess.doc_id,
                close_after,
                open_after,
            });
            return;
        }

        self.spawn_background_save(
            sess,
            dest,
            force_save_as,
            close_after,
            open_after,
            ctx.clone(),
        );
    }

    fn spawn_background_save(
        &mut self,
        sess_snapshot: DocumentSession,
        dest: PathBuf,
        _is_save_as: bool,
        close_after: bool,
        open_after: Option<PendingOpenRequest>,
        ctx: egui::Context,
    ) {
        // Keep external-modification baseline check whenever writing back to `current_file_path` (including case-insensitive aliases)!
        let baseline = if self
            .current_file_path
            .as_deref()
            .is_some_and(|cur| paths_refer_to_same_destination(cur, &dest))
        {
            self.file_baseline
        } else {
            None
        };
        let coord = self.save_coordinator.clone();
        // B1 & M3: Allocate monotonic request sequence AND reserve in-flight save guard synchronously
        // on the UI thread BEFORE spawning the background worker!
        let req_seq = coord.allocate_request_seq();
        let inflight_guard = coord.begin_inflight_save_guard();
        let tx = self.save_tx.clone();
        let doc_id = sess_snapshot.doc_id;
        let expected_revision = sess_snapshot.current_revision();
        self.status_banner = Some("正在校验并原子写入 PDF 文件…".into());

        thread::spawn(move || {
            let res = coord
                .save_session_with_seq(req_seq, sess_snapshot, &dest, baseline)
                .map_err(|e| e.to_string());
            let durable_fallback = if res.is_err() {
                coord.latest_durable_outcome(&dest)
            } else {
                None
            };
            // Drop in-flight reservation BEFORE notifying UI so save-and-close doesn't count
            // its own completed save as still active!
            drop(inflight_guard);
            let _ = tx.send(AsyncSaveMessage::Completed {
                doc_id,
                request_seq: req_seq,
                expected_revision,
                path: dest,
                result: res,
                durable_fallback,
                close_after,
                open_after,
            });
            ctx.request_repaint();
        });
    }

    fn trigger_ai_font_synthesis(&mut self, ctx: &egui::Context) {
        if self.prefs.ai_font_provider.kind == AiFontProviderKind::Disabled {
            self.ai_settings_draft = Some(self.prefs.ai_font_provider.clone());
            self.show_ai_settings_modal = true;
            self.status_banner = Some(
                "请先选择本地模型服务或配置外部大模型 API 接口，保存后即可一键复现原扫描字体".into(),
            );
            return;
        }
        if self.editor.ime.is_composing() {
            self.status_banner = Some("请先按空格或回车确认当前输入法候选词后再执行 AI 复现".into());
            return;
        }
        let Some(block_id) = self.editor.active_block else {
            return;
        };
        if self.editor.engine != BlockEngineKind::ScannedImage {
            return;
        }
        let page_index = self.editor.page_index;
        let target_text = self.editor.draft_plain_text().to_string();
        if target_text.trim().is_empty() {
            self.status_banner = Some("当前文字为空，如需无痕清理请点击「智能擦除」".into());
            return;
        }
        let target_rect = self.editor.draft_geometry.page_bounds();
        let scan_params = self.editor.draft_scan_params;

        // Commit current text/geometry edits first so the revision reflects `target_text` while AI runs in background
        if let Some(sess) = &mut self.session {
            if self.editor.commit_to_document(sess).is_some() {
                self.on_revision_changed();
            }
        }
        self.canvas_state.toolbar_anchor = None;

        let Some(sess_snapshot) = self.session.clone() else {
            return;
        };
        let Some(expected_block_version) = sess_snapshot.block(block_id).map(|b| b.version) else {
            return;
        };
        let expected_revision = sess_snapshot.current_revision();
        let expected_editor_mutation = self.editor.mutation_counter;
        self.ai_synth_generation = self.ai_synth_generation.wrapping_add(1);
        let request_gen = self.ai_synth_generation;
        let doc_id = sess_snapshot.doc_id;
        let cfg = self.prefs.ai_font_provider.clone();
        let badge = cfg.kind.short_badge();
        let tx = self.ai_tx.clone();
        let ctx_cl = ctx.clone();

        struct InflightAiGuard(Arc<AtomicUsize>);
        impl Drop for InflightAiGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let inflight = self.inflight_ai_synth.clone();
        inflight.fetch_add(1, Ordering::SeqCst);
        self.status_banner = Some(format!("⟳ 正在调用 {badge} 按原扫描笔锋复现「{target_text}」…"));

        thread::spawn(move || {
            let _guard = InflightAiGuard(inflight);
            let res = prepare_synthesis_request_from_session(
                &sess_snapshot,
                page_index,
                block_id,
                &target_text,
                target_rect,
                &scan_params,
            )
            .and_then(|req| synthesize_with_config(&cfg, &req))
            .map(|resp| SynthesizedScanPatch {
                for_plain_text: target_text.clone(),
                width: resp.rgba_width,
                height: resp.rgba_height,
                rgba_pixels: Arc::from(resp.rgba_pixels.into_boxed_slice()),
                provider_label: resp.provider_label,
            });
            let _ = tx.send(AsyncAiSynthMessage::Completed {
                doc_id,
                request_gen,
                expected_revision,
                expected_block_version,
                expected_editor_mutation,
                block_id,
                expected_plain_text: target_text,
                result: res,
            });
            ctx_cl.request_repaint();
        });
    }

    fn trigger_export_png(&mut self, ctx: &egui::Context) {
        if self.editor.ime.is_composing() {
            self.status_banner = Some("请先按空格或回车确认当前输入法候选词后再导出图片".into());
            return;
        }
        if self.session.is_none() {
            return;
        }
        let default_png = format!(
            "{}_第{}页.png",
            self.document_title.trim_end_matches(".pdf"),
            self.current_page + 1
        );
        // M14: Choose destination BEFORE committing active draft so cancelling dialog never mutates history!
        let Some(dest) = rfd::FileDialog::new()
            .set_title("导出当前页为高清 PNG 图片")
            .set_file_name(&default_png)
            .add_filter("PNG 图像 (*.png)", &["png"])
            .save_file()
        else {
            return;
        };

        if !self.commit_active_draft_if_any() {
            return;
        }
        let Some(sess_snapshot) = self.session.clone() else {
            return;
        };
        let rev = sess_snapshot.current_revision();
        let page = self.current_page;
        let extra_fonts = self.assets.fonts_dir.clone();
        let tx = self.png_tx.clone();
        struct InflightCounterGuard(Arc<AtomicUsize>);
        impl Drop for InflightCounterGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let inflight = self.inflight_png_exports.clone();
        inflight.fetch_add(1, Ordering::SeqCst);
        let ctx_cl = ctx.clone();
        self.status_banner = Some("正在后台渲染并原子导出高清 PNG 图片…".into());

        thread::spawn(move || {
            let _guard = InflightCounterGuard(inflight);
            let mut worker_cat =
                FontCatalog::load_essential_system_fonts(extra_fonts.as_deref());
            let res = PageRenderer::export_page_png_bytes(
                &sess_snapshot,
                rev,
                page,
                200.0,
                &mut worker_cat,
            )
            .and_then(|png| atomic_write_bytes_to_path(&dest, &png))
            .map_err(|e| e.to_string());
            let _ = tx.send(AsyncPngExportMessage::Completed {
                path: dest,
                result: res,
            });
            ctx_cl.request_repaint();
        });
    }

    fn perform_undo(&mut self) {
        if self.editor.is_active() {
            let prev_scan = self.editor.draft_scan_params;
            if self.editor.undo_draft(&mut self.catalog)
                && self.editor.engine == BlockEngineKind::ScannedImage
                && self.editor.draft_scan_params != prev_scan
            {
                if let Some(bid) = self.editor.active_block {
                    self.request_clean_surface_with_params(
                        bid,
                        self.editor.page_index,
                        false,
                        self.last_pixels_per_point,
                        Some(self.editor.draft_scan_params),
                    );
                }
            }
        } else if let Some(sess) = &mut self.session {
            if sess.undo().is_some() {
                self.on_revision_changed();
            }
        }
    }

    fn perform_redo(&mut self) {
        if self.editor.is_active() {
            let prev_scan = self.editor.draft_scan_params;
            if self.editor.redo_draft(&mut self.catalog)
                && self.editor.engine == BlockEngineKind::ScannedImage
                && self.editor.draft_scan_params != prev_scan
            {
                if let Some(bid) = self.editor.active_block {
                    self.request_clean_surface_with_params(
                        bid,
                        self.editor.page_index,
                        false,
                        self.last_pixels_per_point,
                        Some(self.editor.draft_scan_params),
                    );
                }
            }
        } else if let Some(sess) = &mut self.session {
            if sess.redo().is_some() {
                self.on_revision_changed();
            }
        }
    }

    fn render_top_command_bar(&mut self, ui: &mut egui::Ui, enabled: bool) {
        let ctx = ui.ctx().clone();
        let top_frame = egui::Frame::NONE
            .fill(self.tokens.app_chrome)
            .inner_margin(egui::Margin::symmetric(14, 7))
            .stroke(egui::Stroke::new(1.0, self.tokens.hairline_border));

        egui::Panel::top("pdf_top_command_bar")
            .exact_size(48.0)
            .frame(top_frame)
            .show(ui, |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                ui.horizontal_centered(|ui| {
                    if ui
                        .button("打开")
                        .on_hover_text(format!("打开本地 PDF 文档 ({}O)", cmd_key_prefix()))
                        .clicked()
                    {
                        self.request_open_document(PendingOpenRequest::PickFileDialog);
                    }

                    let has_doc = self.session.is_some();
                    if ui
                        .add_enabled(has_doc, egui::Button::new("保存"))
                        .on_hover_text(format!("保存修改 ({}S)", cmd_key_prefix()))
                        .clicked()
                    {
                        self.trigger_save(false, false, None, &ctx);
                    }

                    ui.separator();

                    // U7: Reflect real draft/document undo & redo availability!
                    let can_undo = if self.editor.is_active() {
                        self.editor.can_undo()
                    } else {
                        self.session.as_ref().is_some_and(|s| s.can_undo())
                    };
                    let can_redo = if self.editor.is_active() {
                        self.editor.can_redo()
                    } else {
                        self.session.as_ref().is_some_and(|s| s.can_redo())
                    };

                    if ui
                        .add_enabled(can_undo, egui::Button::new("撤销"))
                        .on_hover_text(format!("撤销 ({}Z)", cmd_key_prefix()))
                        .clicked()
                    {
                        self.perform_undo();
                    }
                    if ui
                        .add_enabled(can_redo, egui::Button::new("重做"))
                        .on_hover_text(format!("重做 ({})", redo_shortcut_hint()))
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

                    let full_title = if self.session.is_some() {
                        let dirty_dot = if self.has_unsaved_changes() { "  •" } else { "" };
                        let unlock_tag = if self.was_auto_unlocked { "  [已解密]" } else { "" };
                        format!("{}{}{}", self.document_title, unlock_tag, dirty_dot)
                    } else {
                        "PDF 编辑器 · 纯本地双引擎".to_string()
                    };
                    let display_title = self.format_top_bar_title();
                    ui.add_space((ui.available_width() * 0.14).clamp(6.0, 180.0));
                    ui.label(
                        egui::RichText::new(display_title)
                            .size(14.5)
                            .strong()
                            .color(self.tokens.text_primary),
                    )
                    .on_hover_text(full_title);

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
                            ui.label(egui::RichText::new("扫描件 AI 字体复现").strong());
                            if ui
                                .button(format!(
                                    "AI 字体复现接口设置（当前：{}）…",
                                    self.prefs.ai_font_provider.kind.short_badge()
                                ))
                                .clicked()
                            {
                                ui.close();
                                self.ai_settings_draft = Some(self.prefs.ai_font_provider.clone());
                                self.show_ai_settings_modal = true;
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

                        ui.add_enabled_ui(has_doc, |ui| {
                            ui.menu_button("导出 ▾", |ui| {
                                if ui
                                    .button(format!("另存为 PDF… ({}S)", cmd_shift_prefix()))
                                    .clicked()
                                {
                                    ui.close();
                                    self.trigger_save(true, false, None, &ctx);
                                }
                                if ui.button("导出当前页为 PNG 图片…").clicked() {
                                    ui.close();
                                    self.trigger_export_png(&ctx);
                                }
                            });
                        });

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
            });
    }

    fn render_bottom_status_bar(&mut self, ui: &mut egui::Ui, enabled: bool) {
        let bar_frame = egui::Frame::NONE
            .fill(self.tokens.app_chrome)
            .inner_margin(egui::Margin::symmetric(14, 5))
            .stroke(egui::Stroke::new(1.0, self.tokens.hairline_border));

        egui::Panel::bottom("pdf_bottom_status_bar")
            .exact_size(38.0)
            .frame(bar_frame)
            .show(ui, |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                ui.spacing_mut().interact_size = egui::vec2(28.0, 26.0);
                ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
                ui.horizontal_centered(|ui| {
                    if let Some(sess) = &self.session {
                        ui.label(
                            egui::RichText::new(format!(
                                "第 {} / {} 页",
                                self.current_page + 1,
                                self.page_count
                            ))
                            .size(12.5)
                            .strong()
                            .color(self.tokens.text_primary),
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
                            "⟳ 正在离线识别本页扫描文字…（按住空白处可直接拖动页面）".to_string()
                        } else if vec_cnt > 0 && scan_cnt > 0 {
                            format!("混合页面 · 电子段落 {vec_cnt} 处 / 扫描区域 {scan_cnt} 处（单击改字，拖空白移动）")
                        } else if vec_cnt > 0 {
                            format!("电子文本 · 可直接编辑 {vec_cnt} 处段落（单击文字修改，拖动页面移动）")
                        } else if scan_cnt > 0 {
                            format!("扫描文档 · 离线识别 {scan_cnt} 处文字（单击黄框修改，拖动页面移动）")
                        } else if self.assets.models_dir.is_none() {
                            "未检测到离线 OCR 模型 · 仍可使用「框选修复」智能擦除或双击插入文字".to_string()
                        } else {
                            "双击空白处可插入新段落 · 或使用顶部「框选修复」选区识别".to_string()
                        };
                        let reserved_right_px = 276.0f32;
                        let cap_budget_chars = (((ui.available_width() - reserved_right_px) / 13.0)
                            .floor() as usize)
                            .clamp(10, 64);
                        ui.label(
                            egui::RichText::new(ellipsize_chars(&cap_text, cap_budget_chars))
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
                        let reserved_right_px = if self.session.is_some() { 276.0 } else { 16.0 };
                        let banner_budget_chars =
                            (((ui.available_width() - reserved_right_px) / 13.0).floor() as usize)
                                .min(56);
                        let is_warn = msg.contains('⚠') || msg.contains("失败");
                        let col = if is_warn {
                            self.tokens.scan_accent
                        } else {
                            self.tokens.accent_text
                        };
                        ui.separator();
                        if banner_budget_chars >= 6 {
                            let short_msg = ellipsize_chars(msg, banner_budget_chars);
                            ui.label(egui::RichText::new(short_msg).size(12.0).color(col))
                                .on_hover_text(msg);
                        } else {
                            // R3-U3: Preserve compact hoverable warning indicator even on narrow windows!
                            let badge = if is_warn { "⚠ 提示" } else { "● 提示" };
                            ui.label(egui::RichText::new(badge).size(12.0).strong().color(col))
                                .on_hover_text(msg);
                        }
                    }

                    if self.session.is_some() {
                        let (pw, ph) = self
                            .page_specs
                            .get(self.current_page as usize)
                            .copied()
                            .map(ViewportState::display_dimensions_pt)
                            .unwrap_or((595.0, 842.0));
                        let csize = self.last_canvas_size;

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button("适应页宽")
                                .on_hover_text("放大以横向铺满画布宽度并居中")
                                .clicked()
                            {
                                self.viewport.fit_page_width(csize, pw);
                                self.viewport.clamp_pan(csize, pw, ph);
                                self.schedule_visible_page_jobs();
                            }
                            if ui
                                .button("适应整页")
                                .on_hover_text("完整显示整页内容并在窗口正中对齐")
                                .clicked()
                            {
                                self.viewport.fit_page_in_canvas(csize, pw, ph);
                                self.schedule_visible_page_jobs();
                            }
                            if ui.button("+").on_hover_text("围绕中心放大视图").clicked() {
                                self.step_zoom_in();
                            }
                            if ui
                                .button(format!("{:.0}%", self.viewport.zoom * 100.0))
                                .on_hover_text(format!(
                                    "点击重置为 100% 实际大小并居中 ({}0)",
                                    cmd_key_prefix()
                                ))
                                .clicked()
                            {
                                self.viewport.set_zoom_around_center(1.0, csize, pw, ph);
                                self.schedule_visible_page_jobs();
                            }
                            if ui.button("−").on_hover_text("围绕中心缩小视图").clicked() {
                                self.step_zoom_out();
                            }
                        });
                    }
                });
                });
            });
    }

    fn render_thumbnail_rail(&mut self, ui: &mut egui::Ui, enabled: bool) {
        let Some(rev) = self.session.as_ref().map(|s| s.current_revision()) else {
            return;
        };
        if !self.prefs.show_thumbnails {
            return;
        }
        let rail_frame = egui::Frame::NONE
            .fill(self.tokens.app_chrome)
            .inner_margin(egui::Margin::symmetric(10, 10))
            .stroke(egui::Stroke::new(1.0, self.tokens.hairline_border));

        let mut clicked_page = None;
        egui::Panel::left("pdf_thumbnail_rail")
            .size_range(128.0..=180.0)
            .frame(rail_frame)
            .show(ui, |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("页面  {}", self.page_count))
                            .size(13.0)
                            .strong()
                            .color(self.tokens.text_primary),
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
                            .copied()
                            .map(|s| {
                                let (w, h) = ViewportState::display_dimensions_pt(s);
                                (h.max(1.0) / w.max(1.0)) as f32
                            })
                            .unwrap_or(1.414);
                        let thumb_size =
                            egui::vec2(thumb_w, (thumb_w * aspect).clamp(64.0, 190.0));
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
                        } else if ui.is_rect_visible(rect) {
                            // U4: Dynamically schedule thumbnails for scrolled-into-view pages (e.g. Page 80)!
                            if let Some(sess) = self.session.clone() {
                                let thumb_dpi_milli =
                                    self.safe_dpi_milli_for_page(p, 36.0, 2 * 1024 * 1024);
                                let key = JobKey {
                                    doc_id: sess.doc_id,
                                    revision: rev,
                                    page_index: p,
                                    generation: self.generation,
                                    kind: JobKind::ThumbnailRender {
                                        dpi_milli: thumb_dpi_milli,
                                    },
                                };
                                if !self.failed_render_keys.contains(&key)
                                    && self.requested_thumbnails.insert((p, rev))
                                {
                                    self.enqueue_scheduled_job(ScheduledJob {
                                        priority: JobPriority::P4Thumbnail,
                                        key,
                                        request: WorkerRequest::FullPageRender {
                                            session: sess,
                                            dpi: thumb_dpi_milli as f32 / 1000.0,
                                            original: false,
                                        },
                                    });
                                }
                            }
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
                                        self.tokens.accent_text
                                    } else {
                                        self.tokens.text_muted
                                    }),
                            );
                        });
                        ui.add_space(8.0);
                    }
                });
                });
            });

        if let Some(target_p) = clicked_page {
            if self.commit_active_draft_if_any() {
                self.current_page = target_p;
                self.editor_interaction_token = self.editor_interaction_token.wrapping_add(1);
                let (pw, ph) = self
                    .page_specs
                    .get(target_p as usize)
                    .copied()
                    .map(ViewportState::display_dimensions_pt)
                    .unwrap_or((595.0, 842.0));
                let rendered_w = (pw * self.viewport.zoom) as f32;
                self.viewport.pan_offset = egui::vec2(
                    ((self.last_canvas_size.x - rendered_w) * 0.5).max(20.0),
                    58.0,
                );
                self.viewport.clamp_pan(self.last_canvas_size, pw, ph);
                self.schedule_visible_page_jobs();
                if self.viewport.comparing_original && self.original_textures.get(&target_p).is_none()
                {
                    self.request_original_page_render(target_p);
                }
            }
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
                        self.request_open_document(PendingOpenRequest::PickFileDialog);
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
                            self.request_open_document(
                                PendingOpenRequest::BuiltinElectronicSample,
                            );
                        }
                        if ui
                            .button("体验扫描件离线 OCR 示例")
                            .on_hover_text("一键生成带纸纹噪点与签章横线的扫描件 PDF，测试纯本地 OCR 与背景修复")
                            .clicked()
                        {
                            self.request_open_document(PendingOpenRequest::BuiltinScannedSample);
                        }
                    });

                    ui.add_space(14.0);
                    ui.label(
                        egui::RichText::new("● 所有处理均在本机离线完成 · 支持直接拖拽 PDF 到此窗口")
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
            self.request_open_document(PendingOpenRequest::DiskPath(p));
        }
    }

    fn render_floating_tool_pill(&mut self, ctx: &egui::Context, canvas_rect: egui::Rect) {
        if self.has_blocking_modal() {
            return;
        }
        let pos = egui::pos2(canvas_rect.center().x, canvas_rect.min.y + 10.0);
        let pill_frame = egui::Frame::NONE
            .fill(self.tokens.surface_elevated)
            .stroke(egui::Stroke::new(1.0, self.tokens.hairline_border))
            .corner_radius(egui::CornerRadius::same(18))
            .inner_margin(egui::Margin::symmetric(8, 5))
            .shadow(egui::Shadow {
                offset: [0, 3],
                blur: 12,
                spread: 0,
                color: egui::Color32::from_black_alpha(if self.tokens.is_dark { 95 } else { 32 }),
            });

        egui::Area::new(egui::Id::unique("pdf_three_tool_pill"))
            .pivot(egui::Align2::CENTER_TOP)
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                pill_frame.show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.spacing_mut().interact_size = egui::vec2(30.0, 28.0);
                    ui.horizontal(|ui| {
                        for tool in [
                            ActiveTool::Edit,
                            ActiveTool::RegionRepair,
                            ActiveTool::HandPan,
                        ] {
                            let selected = self.active_tool == tool;
                            let txt_color = if selected {
                                egui::Color32::WHITE
                            } else {
                                self.tokens.text_primary
                            };
                            let fill_color = if selected {
                                self.tokens.vector_accent
                            } else {
                                egui::Color32::TRANSPARENT
                            };
                            let btn = egui::Button::new(
                                egui::RichText::new(format!("  {}  ", tool.label()))
                                    .size(13.5)
                                    .strong()
                                    .color(txt_color),
                            )
                            .fill(fill_color)
                            .stroke(egui::Stroke::NONE)
                            .corner_radius(egui::CornerRadius::same(14));

                            if ui.add(btn).on_hover_text(tool.tooltip()).clicked() {
                                if tool != ActiveTool::Edit {
                                    if self.commit_active_draft_if_any() {
                                        self.active_tool = tool;
                                    }
                                } else {
                                    self.active_tool = tool;
                                }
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
                                .button(
                                    egui::RichText::new(mode_lbl)
                                        .size(12.5)
                                        .color(self.tokens.text_primary),
                                )
                                .on_hover_text("点击切换框选后的动作：离线 OCR 识别并改字，或直接智能修复底纹擦除")
                                .clicked()
                            {
                                self.canvas_state.region_erase_only_mode =
                                    !self.canvas_state.region_erase_only_mode;
                            }
                        }
                    });
                });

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
                                    egui::RichText::new("单击文字直接编辑 · 按住页面空白处可直接拖动文档")
                                        .size(12.0)
                                        .color(self.tokens.text_primary),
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
        let modal_active = self.has_blocking_modal();
        if modal_active {
            // R2-M2: Paint a true modal backdrop scrim blocking visual & pointer distractions!
            let screen = ctx.content_rect();
            let scrim = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Middle,
                egui::Id::unique("pdf_modal_scrim"),
            ));
            scrim.rect_filled(
                screen,
                egui::CornerRadius::ZERO,
                egui::Color32::from_rgba_unmultiplied(0x0B, 0x0F, 0x19, 130),
            );
        } else {
            // 1. Drag-and-drop file handling ONLY when no blocking modal is open (fixes B6 & R2-M2!)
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
                self.handle_dropped_file_path(f.path().to_path_buf());
                break;
            }
        }

        // 2. B6: Unsaved changes confirmation modal before opening/replacing document
        if let Some(pending_open) = self.pending_open_modal.clone() {
            egui::Window::new("打开新文档前是否保存修改")
                .order(egui::Order::Foreground)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!(
                        "当前文档「{}」有未保存的修改，切换文档前是否保存？",
                        self.document_title
                    ));
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui.button("保存并继续打开").clicked() {
                            self.pending_open_modal = None;
                            self.trigger_save(false, false, Some(pending_open.clone()), ctx);
                        }
                        if ui.button("不保存直接打开").clicked() {
                            self.pending_open_modal = None;
                            self.execute_open_request_now(pending_open);
                        }
                        if ui.button("取消").clicked() {
                            self.pending_open_modal = None;
                        }
                    });
                });
        }

        // 3. Password prompt modal for user-password encrypted PDFs
        let mut submit_pw = false;
        let mut cancel_pw = false;
        if let Some(pw_state) = &mut self.password_modal {
            egui::Window::new("受密码保护的 PDF 文档")
                .order(egui::Order::Foreground)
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
                    if !edit_resp.has_focus() && pw_state.password_input.is_empty() {
                        edit_resp.request_focus();
                    }
                    if let Some(err) = &pw_state.error_msg {
                        ui.add_space(4.0);
                        let err_col = if self.tokens.is_dark {
                            egui::Color32::from_rgb(0xF8, 0x71, 0x71)
                        } else {
                            egui::Color32::from_rgb(0xDC, 0x26, 0x26)
                        };
                        ui.label(egui::RichText::new(err).color(err_col));
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let enter_hit =
                            edit_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.button("解锁并打开").clicked() || enter_hit {
                            submit_pw = true;
                        }
                        if ui.button("取消").clicked() {
                            cancel_pw = true;
                        }
                    });
                });
        }
        if cancel_pw {
            self.password_modal = None;
        } else if submit_pw {
            let _ = self.submit_password_modal();
        }

        // 4. R2-N1 & R2-B2: Digital signature overwrite confirmation modal preserving full continuation!
        if let Some(sig_confirm) = self.show_signature_confirm_modal.clone() {
            egui::Window::new("数字签名失效确认")
                .order(egui::Order::Foreground)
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
                            if !self.durable_overwrite_confirmed {
                                self.confirmed_decrypted_overwrite = false;
                            }
                            self.trigger_save(
                                true,
                                sig_confirm.close_after,
                                sig_confirm.open_after.clone(),
                                ctx,
                            );
                        }
                        if ui.button("确认覆盖保存").clicked() {
                            self.show_signature_confirm_modal = None;
                            self.confirmed_signature_overwrite = true;
                            if let Some(sess) = self
                                .session
                                .clone()
                                .filter(|s| s.doc_id == sig_confirm.doc_id)
                            {
                                self.spawn_background_save(
                                    sess,
                                    sig_confirm.dest,
                                    false,
                                    sig_confirm.close_after,
                                    sig_confirm.open_after,
                                    ctx.clone(),
                                );
                            }
                        }
                        if ui.button("取消").clicked() {
                            self.show_signature_confirm_modal = None;
                            if !self.durable_overwrite_confirmed {
                                self.confirmed_decrypted_overwrite = false;
                                self.confirmed_signature_overwrite = false;
                            }
                        }
                    });
                });
        }

        // 4b. B5 & R2-B2: Encrypted-original unencrypted overwrite confirmation modal (chains into signature modal if also signed!)
        if let Some(enc_confirm) = self.show_unencrypted_overwrite_modal.clone() {
            egui::Window::new("加密文档保存保护")
                .order(egui::Order::Foreground)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("原 PDF 受密码加密或权限保护。保存修改后的文档将输出为无密码的标准 PDF。");
                    ui.label("建议选择「另存为新文件」保留原始加密文件，或确认移除密码覆盖原文件：");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("另存为新文件…（推荐）").clicked() {
                            self.show_unencrypted_overwrite_modal = None;
                            self.trigger_save(
                                true,
                                enc_confirm.close_after,
                                enc_confirm.open_after.clone(),
                                ctx,
                            );
                        }
                        if ui.button("确认无密码覆盖原文件").clicked() {
                            self.show_unencrypted_overwrite_modal = None;
                            self.confirmed_decrypted_overwrite = true;
                            if self.requires_signature_overwrite_confirmation(&enc_confirm.dest) {
                                self.show_signature_confirm_modal = Some(enc_confirm);
                            } else if let Some(sess) = self
                                .session
                                .clone()
                                .filter(|s| s.doc_id == enc_confirm.doc_id)
                            {
                                self.spawn_background_save(
                                    sess,
                                    enc_confirm.dest,
                                    false,
                                    enc_confirm.close_after,
                                    enc_confirm.open_after,
                                    ctx.clone(),
                                );
                            }
                        }
                        if ui.button("取消").clicked() {
                            self.show_unencrypted_overwrite_modal = None;
                        }
                    });
                });
        }

        // 5. Unsaved changes / in-flight save or PNG export close protection
        if ctx.input(|i| i.viewport().close_requested()) {
            match self.evaluate_close_request(false) {
                CloseDecision::AllowImmediateClose => {}
                CloseDecision::WaitInflightSave => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.status_banner = Some("正在完成文件落盘保存/导出，请稍候…".into());
                }
                CloseDecision::PromptUnsavedChanges => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.show_close_modal = true;
                }
            }
        }

        if self.show_ai_settings_modal {
            // M9: Edit an isolated draft copy so 「取消」 genuinely discards unsaved changes!
            let mut draft = self
                .ai_settings_draft
                .take()
                .unwrap_or_else(|| self.prefs.ai_font_provider.clone());
            let mut save_and_close = false;
            let mut cancel_and_close = false;
            egui::Window::new("AI 字体复现接口设置")
                .order(egui::Order::Foreground)
                .collapsible(false)
                .resizable(false)
                .default_width(480.0)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(
                            "默认已启用纯 Rust 离线视觉字体匹配与同页真字拼贴。当原扫描件含罕见花体、老铅字或手写体时，可在此选配本地模型或外部 API：",
                        )
                        .size(12.5)
                        .color(self.tokens.text_muted),
                    );
                    ui.add_space(8.0);

                    let cur_kind = draft.kind;
                    for candidate in [
                        AiFontProviderKind::Disabled,
                        AiFontProviderKind::LocalHttp,
                        AiFontProviderKind::OpenAiCompatible,
                        AiFontProviderKind::GeminiApi,
                    ] {
                        if ui
                            .radio(cur_kind == candidate, candidate.label())
                            .clicked()
                        {
                            draft.apply_preset_if_switching(candidate);
                        }
                    }

                    if draft.kind != AiFontProviderKind::Disabled {
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        egui::Grid::new("ai_font_provider_cfg_grid")
                            .num_columns(2)
                            .spacing([10.0, 8.0])
                            .show(ui, |ui| {
                                ui.label("接口地址 (URL):");
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.endpoint_url)
                                        .desired_width(330.0),
                                );
                                ui.end_row();

                                ui.label("模型名称 (Model):");
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.model_name)
                                        .desired_width(330.0),
                                );
                                ui.end_row();

                                ui.label("API Key:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.api_key)
                                        .password(true)
                                        .hint_text(
                                            if draft.kind == AiFontProviderKind::LocalHttp {
                                                "本地无鉴权服务可留空"
                                            } else {
                                                "请输入 API Key（仅按需请求时使用）"
                                            },
                                        )
                                        .desired_width(330.0),
                                );
                                ui.end_row();

                                ui.label("请求超时 (秒):");
                                ui.add(egui::Slider::new(&mut draft.timeout_secs, 10..=300));
                                ui.end_row();
                            });

                        ui.add_space(6.0);
                        ui.checkbox(
                            &mut draft.persist_api_key,
                            "在本机配置文件（明文，仅限当前用户权限）中记住 API Key（取消勾选则仅本次运行有效）",
                        );

                        if draft.kind == AiFontProviderKind::LocalHttp {
                            ui.checkbox(
                                &mut draft.allow_lan_local_http,
                                "允许连接局域网私有内网推理节点（仅限 10.x / 172.16-31.x / 192.168.x / .local）",
                            );
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(
                                    "本地协议说明：POST JSON 包含 reference_image_base64、clean_background_base64、source_text、target_text；返回 {\"image_base64\": \"...\"} 或 Ollama images 数组即可。",
                                )
                                .size(11.5)
                                .color(self.tokens.text_muted),
                            );
                        }
                    }

                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button(
                                egui::RichText::new("  保存设置  ")
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            )
                            .clicked()
                        {
                            save_and_close = true;
                        }
                        if ui.button("取消").clicked() {
                            cancel_and_close = true;
                        }
                    });
                });
            if save_and_close {
                self.prefs.ai_font_provider = draft;
                save_user_preferences(&self.prefs);
                self.show_ai_settings_modal = false;
                self.ai_settings_draft = None;
            } else if cancel_and_close {
                self.show_ai_settings_modal = false;
                self.ai_settings_draft = None;
            } else {
                self.ai_settings_draft = Some(draft);
            }
        }

        if self.show_close_modal {
            egui::Window::new("尚未保存修改")
                .order(egui::Order::Foreground)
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
                            self.trigger_save(false, true, None, ctx);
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
    pub fn render_workspace_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.last_pixels_per_point = ctx.pixels_per_point().clamp(0.5, 4.0);
        let reported_max_tex = ctx.input(|i| i.max_texture_side as u32);
        if reported_max_tex >= 256 {
            self.last_max_texture_side = reported_max_tex;
        }
        self.poll_worker_results(&ctx);

        if self.theme_pref == ThemePreference::System {
            self.tokens = apply_modern_theme(&ctx, ThemePreference::System);
        }

        if ctx.input(|i| !i.focused) {
            self.editor.on_window_focus_lost();
        }

        let modal_open = self.has_blocking_modal();
        let shortcuts = if modal_open {
            Vec::new()
        } else {
            ctx.input(|i| {
                poll_global_shortcuts(i, self.editor.is_active(), self.editor.ime.is_composing())
            })
        };
        for sc in shortcuts {
            match sc {
                AppShortcut::OpenFile => {
                    self.request_open_document(PendingOpenRequest::PickFileDialog);
                }
                AppShortcut::Save => self.trigger_save(false, false, None, &ctx),
                AppShortcut::SaveAs => self.trigger_save(true, false, None, &ctx),
                AppShortcut::Undo => self.perform_undo(),
                AppShortcut::Redo => self.perform_redo(),
                AppShortcut::ActualSizeZoom => {
                    let (pw, ph) = self
                        .page_specs
                        .get(self.current_page as usize)
                        .copied()
                        .map(ViewportState::display_dimensions_pt)
                        .unwrap_or((595.0, 842.0));
                    self.viewport
                        .set_zoom_around_center(1.0, self.last_canvas_size, pw, ph);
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

        // R3-B1: Keep all four top/bottom/left/central panels directly on the root `ui` so `CentralPanel`
        // ALWAYS receives the full remaining viewport height; disable panel contents internally during modals!
        self.render_top_command_bar(ui, !modal_open);
        self.render_bottom_status_bar(ui, !modal_open);
        self.render_thumbnail_rail(ui, !modal_open);

        let central_frame = egui::Frame::NONE.fill(self.tokens.canvas_backdrop);
        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ui, |ui| {
                if self.session.is_none() {
                    ui.add_enabled_ui(!modal_open, |ui| {
                        self.render_welcome_screen(ui);
                    });
                } else {
                    let canvas_rect = ui.available_rect_before_wrap();
                    self.last_canvas_size = canvas_rect.size();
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
                    if self.viewport.needs_initial_fit
                        && canvas_rect.width() > 80.0
                        && canvas_rect.height() > 80.0
                    {
                        let (pw, ph) = ViewportState::display_dimensions_pt(box_spec);
                        self.viewport
                            .fit_page_in_canvas(canvas_rect.size(), pw, ph);
                    }
                    let ppp = ui.ctx().pixels_per_point();
                    let target_dpi = self.current_dpi_bucket(ppp);
                    let rev = self.session.as_ref().unwrap().current_revision();

                    if self
                        .page_textures
                        .get(&(self.current_page, rev, target_dpi))
                        .is_none()
                    {
                        // N2: Borrow first when checking failed/in-flight caches; clone only on enqueue!
                        let should_enqueue = self.session.as_ref().and_then(|sess| {
                            let render_key = JobKey {
                                doc_id: sess.doc_id,
                                revision: rev,
                                page_index: self.current_page,
                                generation: self.generation,
                                kind: JobKind::FullPageRender {
                                    dpi_milli: target_dpi,
                                    original: false,
                                },
                            };
                            if !self.failed_render_keys.contains(&render_key)
                                && !self.requested_page_renders.contains(&(
                                    self.current_page,
                                    rev,
                                    target_dpi,
                                ))
                            {
                                Some((render_key, sess.clone()))
                            } else {
                                None
                            }
                        });
                        if let Some((render_key, sess)) = should_enqueue {
                            self.requested_page_renders.insert((
                                self.current_page,
                                rev,
                                target_dpi,
                            ));
                            self.enqueue_scheduled_job(ScheduledJob {
                                priority: JobPriority::P1VisiblePageRender,
                                key: render_key,
                                request: WorkerRequest::FullPageRender {
                                    session: sess,
                                    dpi: target_dpi as f32 / 1000.0,
                                    original: false,
                                },
                            });
                        }
                    }

                    // R3-N2 & N3: Borrow `self.session.as_ref()` when checking cache keys & eligibility;
                    // look up inside bounded multi-page atlas cache!
                    if self.editor.is_active()
                        && self.editor.engine == BlockEngineKind::ScannedImage
                        && self.editor.draft_scan_params.prefer_same_page_glyphs
                        && self.editor.page_index == self.current_page
                        && self.scheduler.is_some()
                    {
                        let pending_job = self.session.as_ref().and_then(|sess| {
                            let atlas_gen = sess.ocr_atlas_generation();
                            let cache_key = (sess.doc_id, self.current_page, atlas_gen);
                            let hit = self
                                .cached_page_glyph_atlases
                                .iter()
                                .any(|(k, _)| *k == cache_key);
                            if !hit
                                && !self.failed_page_atlases.contains(&cache_key)
                                && !self.requested_page_atlases.contains(&cache_key)
                            {
                                Some((cache_key, sess.clone(), atlas_gen))
                            } else {
                                None
                            }
                        });
                        if let Some((cache_key, sess_cloned, atlas_gen)) = pending_job {
                            self.requested_page_atlases.insert(cache_key);
                            let job_key = JobKey {
                                doc_id: sess_cloned.doc_id,
                                revision: sess_cloned.current_revision(),
                                page_index: self.current_page,
                                generation: self.generation,
                                kind: JobKind::PageGlyphAtlas { atlas_gen },
                            };
                            self.enqueue_scheduled_job(ScheduledJob {
                                priority: JobPriority::P0ActiveEditCleanSurface,
                                key: job_key,
                                request: WorkerRequest::PageGlyphAtlas {
                                    session: sess_cloned,
                                    atlas_gen,
                                },
                            });
                        }
                    }

                    let exact_base = self
                        .page_textures
                        .get(&(self.current_page, rev, target_dpi))
                        .cloned();
                    let thumb_fallback = self
                        .thumbnail_textures
                        .get(&(self.current_page, rev))
                        .cloned();
                    let orig_cached = self.original_textures.get(&self.current_page).cloned();
                    let base_tex = exact_base.as_ref().or(thumb_fallback.as_ref());

                    let orig_tex = orig_cached.as_ref();
                    let active_clean_tex = self
                        .active_clean_surface
                        .as_ref()
                        .filter(|(id, _)| {
                            id.revision == rev
                                && id.scan_params_hash
                                    == self.expected_scan_params_hash_for_block(id.block_id)
                        })
                        .map(|(id, t)| (id.block_id, t));
                    let prewarmed_clean_tex = self
                        .prewarmed_clean_surface
                        .as_ref()
                        .filter(|(id, _)| {
                            id.revision == rev
                                && id.scan_params_hash
                                    == self.expected_scan_params_hash_for_block(id.block_id)
                        })
                        .map(|(id, t)| (id.block_id, t));

                    let input_blocked = self.has_blocking_modal();
                    let ai_badge = self.prefs.ai_font_provider.kind.short_badge();
                    let ai_inflight = self.inflight_ai_synth.load(Ordering::SeqCst) > 0;
                    let page_atlas_ref = self.session.as_ref().and_then(|s| {
                        let expected_key = (s.doc_id, self.current_page, s.ocr_atlas_generation());
                        self.cached_page_glyph_atlases
                            .iter()
                            .find(|(k, _)| *k == expected_key)
                            .map(|(_, a)| a)
                    });
                    let canvas_events = {
                        let sess_mut = self.session.as_mut().unwrap();
                        let mut cctx = CanvasRenderContext {
                            session: sess_mut,
                            page_index: self.current_page,
                            page_box_spec: box_spec,
                            active_tool: self.active_tool,
                            input_blocked,
                            viewport: &mut self.viewport,
                            editor: &mut self.editor,
                            catalog: &mut self.catalog,
                            available_families: &self.available_families,
                            base_page_tex: base_tex,
                            original_page_tex: orig_tex,
                            active_clean_tex,
                            prewarmed_clean_tex,
                            page_glyph_atlas: page_atlas_ref,
                            ai_provider_badge: ai_badge,
                            ai_synth_inflight: ai_inflight,
                            state: &mut self.canvas_state,
                            tokens: self.tokens,
                        };
                        render_document_canvas(ui, &mut cctx)
                    };

                    for ev in canvas_events {
                        match ev {
                            CanvasEvent::RequestCleanSurface {
                                block_id,
                                is_hover_prewarm,
                            } => {
                                if !is_hover_prewarm {
                                    self.editor_interaction_token =
                                        self.editor_interaction_token.wrapping_add(1);
                                }
                                self.request_clean_surface(block_id, is_hover_prewarm, ppp);
                            }
                            CanvasEvent::RequestCleanSurfaceWithScanParams { block_id, params } => {
                                self.request_clean_surface_with_params(
                                    block_id,
                                    self.current_page,
                                    false,
                                    ppp,
                                    Some(params),
                                );
                            }
                            CanvasEvent::RevisionChanged => {
                                self.editor_interaction_token =
                                    self.editor_interaction_token.wrapping_add(1);
                                self.on_revision_changed();
                            }
                            CanvasEvent::RequestRegionRepair {
                                page_rect,
                                erase_only,
                            } => {
                                self.request_region_repair(page_rect, erase_only);
                            }
                            CanvasEvent::TriggerAiFontSynthesis => {
                                self.trigger_ai_font_synthesis(&ctx);
                            }
                            CanvasEvent::OpenAiFontSettings => {
                                self.ai_settings_draft = Some(self.prefs.ai_font_provider.clone());
                                self.show_ai_settings_modal = true;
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

impl eframe::App for PdfEditorApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render_workspace_ui(ui);
    }
}

fn ellipsize_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        s.to_string()
    }
}

fn extract_all_page_specs(doc_opt: Option<&Document>, page_count: u32) -> Vec<PageBoxSpec> {
    let default_spec = PageBoxSpec {
        media_box: RectPt::new(0.0, 0.0, 595.0, 842.0),
        crop_box: None,
        rotation: PageRotation::Deg0,
        user_unit: 1.0,
    };
    let Some(d) = doc_opt else {
        return vec![default_spec; page_count as usize];
    };
    // M8: Enumerate `d.get_pages()` ONCE in O(N) instead of calling `resolve_page_object_id` per page!
    let page_ids: Vec<_> = d.get_pages().into_values().collect();
    let mut out = Vec::with_capacity(page_count as usize);
    for p in 0..page_count as usize {
        let spec = page_ids
            .get(p)
            .copied()
            .map(|pid| extract_page_box_spec(d, pid))
            .unwrap_or(default_spec);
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
    use pdf_core::document::{
        BlockContent, EditCapability, EditableBlock, ScanRepairParams, SourceAnchor,
    };
    use pdf_core::export::{materialize_revision, validate_pdf_bytes};
    use pdf_core::geometry::ParagraphGeometry;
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

        assert_eq!(
            app.evaluate_close_request(false),
            CloseDecision::AllowImmediateClose
        );
        assert_eq!(
            app.evaluate_close_request(true),
            CloseDecision::WaitInflightSave
        );

        let bid = app.session.as_ref().unwrap().blocks_on_page(0)[0].id;
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid, &mut app.catalog);
        app.editor
            .handle_text_insert("修改未保存", 1.0, &mut app.catalog);
        assert_eq!(
            app.evaluate_close_request(false),
            CloseDecision::PromptUnsavedChanges
        );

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
        assert!(!blocks.is_empty());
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

        // 2. Scanned agreement sample -> open -> offline pure-Rust OCR -> B3 manual ScanRegion erase -> validate!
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
            PageRenderer::render_full_page_pdf_bytes(&scan_bytes, 0, 180.0).unwrap();
        let (ocr_boxes, _) = ocr.detect_and_recognize(&bmp.to_rgb_image()).unwrap();
        assert!(!ocr_boxes.is_empty());

        // B3 verification: insert manual `ScanRegion` erase-only block over title (`64, 68..520, 105`) and verify ink erased!
        let erase_rect = RectPt::new(60.0, 62.0, 530.0, 105.0);
        let erase_geom = ParagraphGeometry::from_page_rect(erase_rect);
        let region_blk = EditableBlock {
            id: BlockId(0),
            engine: BlockEngineKind::ScannedImage,
            capability: EditCapability::ScanEditable,
            source: SourceAnchor::ScanRegion {
                page_index: 0,
                original_bounds: erase_rect,
                hidden_ocr_glyph_ids: Vec::new(),
                ocr_confidence: 1.0,
            },
            original_content: BlockContent::Deleted,
            original_geometry: erase_geom,
            current: BlockContent::Deleted,
            geometry: erase_geom,
            scan_params: ScanRepairParams::default(),
            synthesized_patch: None,
            z_order: 1,
            dirty: true,
            version: 1,
        };
        let (_, scan_rev) = app
            .session
            .as_mut()
            .unwrap()
            .insert_scan_region_block(region_blk);
        let saved_scan =
            materialize_revision(app.session.as_ref().unwrap(), scan_rev, &mut app.catalog, None)
                .unwrap();
        assert!(validate_pdf_bytes(&saved_scan).is_ok());

        let erased_bmp = PageRenderer::render_full_page_pdf_bytes(&saved_scan, 0, 72.0).unwrap();
        let mut dark_ink_pixels = 0usize;
        for y in 66..98 {
            for x in 68..320 {
                let idx = ((y * erased_bmp.width + x) * 4) as usize;
                if erased_bmp.pixels[idx] < 110 {
                    dark_ink_pixels += 1;
                }
            }
        }
        assert_eq!(
            dark_ink_pixels, 0,
            "B3 failure: manual ScanRegion erase failed to repair dark title ink pixels!"
        );
    }

    #[test]
    fn test_codex_desktop_ux_invariants_style_dirty_ime_and_narrow_toolbar() {
        let mut app = PdfEditorApp::new_headless();
        let elec_bytes = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        app.open_pdf_bytes("contract.pdf".into(), None, elec_bytes.clone(), None)
            .unwrap();
        let blocks: Vec<_> = app
            .session
            .as_ref()
            .unwrap()
            .blocks_on_page(0)
            .into_iter()
            .map(|b| b.id)
            .collect();
        let bid_a = blocks[0];
        let bid_b = blocks[1];

        // 1. B6: Changing ONLY paragraph style (Bold) marks unsaved AND blocks unconfirmed document replacement!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_a, &mut app.catalog);
        app.editor.apply_toolbar_action(
            crate::floating_toolbar::ToolbarAction::ToggleBold,
            app.session.as_mut().unwrap(),
            &mut app.catalog,
        );
        assert!(
            app.has_unsaved_changes(),
            "B6 failure: formatting-only change in active draft was not detected as unsaved!"
        );
        let disp = app.request_open_document(PendingOpenRequest::MemoryBytes {
            display_name: "other.pdf".into(),
            path: None,
            bytes: elec_bytes,
        });
        assert_eq!(disp, OpenDisposition::DeferredPendingUnsavedConfirmation);
        assert_eq!(app.document_title, "contract.pdf");
        app.pending_open_modal = None;
        app.editor.cancel_draft();

        // 2. B7: Hover prewarm completion for block B NEVER evicts pinned active clean surface for block A!
        let ctx = egui::Context::default();
        let rev0 = app.session.as_ref().unwrap().current_revision();
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_a, &mut app.catalog);
        let dummy_img = egui::ColorImage::filled([8, 8], egui::Color32::WHITE);
        let tex_a = ctx.load_texture("a", dummy_img.clone(), egui::TextureOptions::LINEAR);
        let tex_b = ctx.load_texture("b", dummy_img, egui::TextureOptions::LINEAR);
        app.store_clean_surface_texture(bid_a, rev0, tex_a);
        assert!(app.has_pinned_clean_surface_for_active_block());
        // R2-M10: Before first edit, `OriginalPreserved` keeps original crisp Layer 1 visible without reflow jump!
        assert!(!app.editor.should_paint_replacement_glyphs());
        app.editor
            .handle_text_insert("修订", 1.0, &mut app.catalog);
        assert!(app.editor.should_paint_replacement_glyphs());

        app.store_clean_surface_texture(bid_b, rev0, tex_b);
        assert!(
            app.has_pinned_clean_surface_for_active_block(),
            "B7 failure: hover prewarm for block B evicted active clean surface for block A!"
        );
        assert!(app.editor.should_paint_replacement_glyphs());
        app.editor.cancel_draft();

        // 3. M7: Provisional blank-page insert left empty and cancelled MUST NOT undo prior committed edit on block B!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_b, &mut app.catalog);
        app.editor
            .handle_text_insert("【保留修改B】", 1.0, &mut app.catalog);
        let rev1 = app
            .editor
            .commit_to_document(app.session.as_mut().unwrap())
            .unwrap();
        assert_eq!(rev1, RevisionId(1));

        app.editor.begin_provisional_insert(
            0,
            RectPt::new(80.0, 500.0, 260.0, 530.0),
            &mut app.catalog,
        );
        assert_eq!(
            app.editor.click_empty_canvas(app.session.as_mut().unwrap()),
            None
        );
        assert_eq!(
            app.session.as_ref().unwrap().current_revision(),
            RevisionId(1),
            "M7 failure: empty provisional insert undid unrelated block B edit!"
        );
        assert!(app
            .session
            .as_ref()
            .unwrap()
            .block(bid_b)
            .unwrap()
            .current
            .plain_text()
            .contains("【保留修改B】"));

        // 4. M6 + M8 + N2: Protected active block survives OCR population, Ctrl+Enter during IME doesn't leak raw Pinyin, multiline paste keeps `\n`!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_a, &mut app.catalog);
        app.session
            .as_mut()
            .unwrap()
            .populate_detected_scan_blocks(0, Vec::new(), app.editor.active_block);
        app.editor
            .handle_paste_text("第一行粘贴\r\n第二行粘贴", &mut app.catalog);
        assert!(
            app.editor.draft_plain_text().contains("第一行粘贴\n第二行粘贴"),
            "N2 failure: multiline paste stripped newline!"
        );

        app.editor.handle_ime_event(
            &egui::ImeEvent::Preedit {
                text: "zhongguo".to_string(),
                active_range_chars: Some(0..8),
            },
            &mut app.catalog,
        );
        let ctrl = egui::Modifiers {
            command: true,
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(
            app.editor.handle_key_press(
                egui::Key::Enter,
                ctrl,
                app.session.as_mut().unwrap(),
                &mut app.catalog,
            ),
            None
        );
        assert!(!app.editor.draft_plain_text().contains("zhongguo"));
        app.editor.cancel_draft();

        // 5. N3: Narrow viewport clamping on FloatingToolbarAnchor
        let narrow_vp = egui::Rect::from_min_max(egui::pos2(0.0, 48.0), egui::pos2(420.0, 700.0));
        let frame = egui::Rect::from_min_max(egui::pos2(40.0, 180.0), egui::pos2(360.0, 220.0));
        let anchor = crate::floating_toolbar::FloatingToolbarAnchor::compute_initial(
            frame,
            narrow_vp,
            egui::vec2(620.0, 42.0),
        );
        assert!(anchor.rect.max.x <= narrow_vp.max.x - 4.0);
    }

    #[test]
    fn test_r2_save_and_open_preserves_new_draft_and_prewarm_promotion() {
        let mut app = PdfEditorApp::new_headless();
        let elec_a = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        let elec_b = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        app.open_pdf_bytes("DocA.pdf".into(), None, elec_a, None)
            .unwrap();

        let blocks: Vec<_> = app
            .session
            .as_ref()
            .unwrap()
            .blocks_on_page(0)
            .into_iter()
            .map(|b| b.id)
            .collect();
        let (bid_a, bid_b) = (blocks[0], blocks[1]);

        // 1. R2-M4: Hover A BEFORE clicking A -> prewarm completes -> user clicks A -> user hovers B -> B completes!
        // A MUST be promoted to `active_clean_surface` so B's hover completion does NOT evict A!
        let ctx = egui::Context::default();
        let rev0 = app.session.as_ref().unwrap().current_revision();
        let dummy = egui::ColorImage::filled([8, 8], egui::Color32::WHITE);
        let tex_a = ctx.load_texture("pre_a", dummy.clone(), egui::TextureOptions::LINEAR);
        let tex_b = ctx.load_texture("pre_b", dummy, egui::TextureOptions::LINEAR);

        // Hover A completes while editor is STILL IDLE (`active_block == None`)!
        app.store_clean_surface_texture(bid_a, rev0, tex_a);
        assert!(app.active_clean_surface.is_none());
        assert!(app.prewarmed_clean_surface.is_some());

        // Now user clicks A -> activates editing on A and requests clean surface promotion
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_a, &mut app.catalog);
        // R2-M10: Verify `OriginalPreserved` mode uses source glyph geometry before first edit,
        // and switches to `Reflowed` upon first material edit!
        assert_eq!(
            app.editor.layout_mode,
            pdf_core::typography::ParagraphLayoutMode::OriginalPreserved
        );
        app.request_clean_surface(bid_a, false, 1.0);
        // Hover B completes!
        app.store_clean_surface_texture(bid_b, rev0, tex_b);
        assert!(
            app.active_clean_surface
                .as_ref()
                .is_some_and(|(id, _)| id.block_id == bid_a),
            "R2-M4 failure: prewarmed surface A was not promoted to pinned active slot on click!"
        );
        app.editor
            .handle_text_insert("触发重排", 1.0, &mut app.catalog);
        assert_eq!(
            app.editor.layout_mode,
            pdf_core::typography::ParagraphLayoutMode::EditedReflow
        );
        app.editor.cancel_draft();

        // R2-M11: Verify giant 14400x14400 pt (200-inch ISO maximum) page clamps DPI <= 28 MiB budget!
        app.page_specs[0].media_box = RectPt::new(0.0, 0.0, 14_400.0, 14_400.0);
        let giant_dpi = app.current_dpi_bucket(2.0) as f64 / 1000.0;
        let giant_px = ((14_400.0 * giant_dpi / 72.0).ceil() as usize).pow(2) * 4;
        assert!(
            giant_px <= 29 * 1024 * 1024,
            "R2-M11 failure: giant page RGBA size {giant_px} exceeded 28 MiB per-surface cap!"
        );
        app.page_specs[0].media_box = RectPt::new(0.0, 0.0, 595.0, 842.0);

        // 2. R2-B3: Save-and-Open while user enters new text during async save MUST NOT discard the new draft!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_a, &mut app.catalog);
        app.editor
            .handle_text_insert("第一批已保存修改", 1.0, &mut app.catalog);
        let rev1 = app
            .editor
            .commit_to_document(app.session.as_mut().unwrap())
            .unwrap();
        let doc_a_id = app.session.as_ref().unwrap().doc_id;

        // While save of `rev1` is in flight, user starts typing NEW draft text on `bid_b`!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_b, &mut app.catalog);
        app.editor
            .handle_text_insert("保存期间新输入的未保存草稿", 2.0, &mut app.catalog);

        // Simulate async save completion of `rev1` carrying `open_after: Some(DocB)`!
        let _ = app.save_tx.send(AsyncSaveMessage::Completed {
            doc_id: doc_a_id,
            request_seq: 1,
            expected_revision: rev1,
            path: PathBuf::from("DocA.pdf"),
            result: Ok(SaveOutcome {
                doc_id: doc_a_id,
                request_seq: 1,
                saved_revision: rev1,
                new_fingerprint: FileFingerprint {
                    len: 1024,
                    modified: None,
                },
                bytes_written: 1024,
            }),
            durable_fallback: None,
            close_after: false,
            open_after: Some(PendingOpenRequest::MemoryBytes {
                display_name: "DocB.pdf".into(),
                path: None,
                bytes: elec_b,
            }),
        });
        app.poll_worker_results(&ctx);

        assert_eq!(
            app.document_title, "DocA.pdf",
            "R2-B3 failure: async Save-and-Open discarded user's new draft entered during save!"
        );
        assert!(app
            .editor
            .draft_plain_text()
            .contains("保存期间新输入的未保存草稿"));
        app.editor.cancel_draft();

        // 3. R2-M5: Click-away during active IME preedit queues CommitDraft continuation WITHOUT losing preedit!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_a, &mut app.catalog);
        app.editor.handle_ime_event(
            &egui::ImeEvent::Preedit {
                text: "zhongguo".to_string(),
                active_range_chars: Some(0..8),
            },
            &mut app.catalog,
        );
        assert_eq!(
            app.editor.click_empty_canvas(app.session.as_mut().unwrap()),
            None
        );
        assert_eq!(app.editor.ime.preedit, "zhongguo");
        assert_eq!(
            app.editor.pending_ime_transition,
            Some(crate::paragraph_editor::PendingImeTransition::CommitDraft)
        );
        // OS IME resolves candidate "中国" -> continuation fires and commits "中国"!
        app.editor
            .handle_ime_event(&egui::ImeEvent::Commit("中国".to_string()), &mut app.catalog);
        if let Some(crate::paragraph_editor::PendingImeTransition::CommitDraft) =
            app.editor.take_ready_ime_transition()
        {
            app.editor
                .commit_to_document(app.session.as_mut().unwrap());
        }
        assert!(app
            .session
            .as_ref()
            .unwrap()
            .block(bid_a)
            .unwrap()
            .current
            .plain_text()
            .contains("中国"));

        // 4. R2-B5: Manual RegionOcr without OCR models (erase_only = false) MUST fail safely with ZERO document mutation!
        let rev_before_ocr_fail = app.session.as_ref().unwrap().current_revision();
        let blocks_before_ocr_fail = app.session.as_ref().unwrap().blocks_on_page(0).len();
        let sched_no_models = PriorityScheduler::spawn(None, None, None);
        let _ = sched_no_models.enqueue(ScheduledJob {
            priority: JobPriority::P0ActiveEditCleanSurface,
            key: JobKey {
                doc_id: doc_a_id,
                revision: rev_before_ocr_fail,
                page_index: 0,
                generation: 1,
                kind: JobKind::RegionOcr {
                    region_hash: 42,
                    session_token: 1,
                },
            },
            request: WorkerRequest::RegionOcr {
                session: app.session.as_ref().unwrap().clone(),
                region_page_rect: RectPt::new(60.0, 140.0, 260.0, 190.0),
                erase_only: false,
                session_token: 1,
            },
        });
        let active_id = ActiveViewIdentity {
            doc_id: doc_a_id,
            revision: rev_before_ocr_fail,
            min_generation: 1,
        };
        let mut saw_safe_failure = false;
        for _ in 0..50 {
            let (done, _) = sched_no_models.drain_results(active_id);
            if let Some(j) = done.into_iter().next() {
                assert!(matches!(j.payload, WorkerResultPayload::RegionOcrFailed(_)));
                saw_safe_failure = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(saw_safe_failure);
        assert_eq!(
            app.session.as_ref().unwrap().current_revision(),
            rev_before_ocr_fail
        );
        assert_eq!(
            app.session.as_ref().unwrap().blocks_on_page(0).len(),
            blocks_before_ocr_fail
        );
    }

    #[test]
    fn test_r3_windows_winit_empty_preedit_before_commit_and_durable_save_fallback() {
        let mut app = PdfEditorApp::new_headless();
        let elec = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        app.open_pdf_bytes("WinIme.pdf".into(), None, elec, None)
            .unwrap();

        let blocks: Vec<_> = app
            .session
            .as_ref()
            .unwrap()
            .blocks_on_page(0)
            .into_iter()
            .map(|b| b.id)
            .collect();
        let (bid_a, bid_b) = (blocks[0], blocks[1]);

        // 1. R3-B1: Exact Windows `winit-0.30.13` sequence:
        // Preedit("zhongguo") -> click Block B (`SwitchToBlock`) -> Preedit("") -> Commit("中国")!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_a, &mut app.catalog);
        app.editor.handle_ime_event(
            &egui::ImeEvent::Preedit {
                text: "zhongguo".to_string(),
                active_range_chars: Some(0..8),
            },
            &mut app.catalog,
        );
        app.editor.pending_ime_transition =
            Some(crate::paragraph_editor::PendingImeTransition::SwitchToBlock {
                block_id: bid_b,
                caret_pt: pdf_core::geometry::PagePoint::new(80.0, 120.0),
            });

        // Windows sends `Preedit("", None)` BEFORE `Commit("中国")`!
        app.editor.handle_ime_event(
            &egui::ImeEvent::Preedit {
                text: String::new(),
                active_range_chars: None,
            },
            &mut app.catalog,
        );
        assert_eq!(
            app.editor.take_ready_ime_transition(),
            None,
            "R3-B1 failure: Windows empty Preedit(\"\") prematurely fired pending transition before Commit(\"中国\")!"
        );

        // Next event (or next frame): Windows sends `Commit("中国")`!
        app.editor
            .handle_ime_event(&egui::ImeEvent::Commit("中国".to_string()), &mut app.catalog);
        let ready = app.editor.take_ready_ime_transition();
        assert_eq!(
            ready,
            Some(crate::paragraph_editor::PendingImeTransition::SwitchToBlock {
                block_id: bid_b,
                caret_pt: pdf_core::geometry::PagePoint::new(80.0, 120.0),
            }),
            "R3-B1 failure: Commit(\"中国\") did not release pending SwitchToBlock transition!"
        );
        // Execute the switch: commit Block A, then begin editing Block B
        app.editor.commit_to_document(app.session.as_mut().unwrap());
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_b, &mut app.catalog);
        assert!(
            app.session
                .as_ref()
                .unwrap()
                .block(bid_a)
                .unwrap()
                .current
                .plain_text()
                .contains("中国"),
            "R3-B1 failure: committed IME candidate '中国' was lost from Block A!"
        );
        assert!(
            !app.editor.draft_plain_text().contains("中国"),
            "R3-B1 failure: committed IME candidate '中国' leaked into Block B!"
        );
        app.editor.cancel_draft();

        // 2. R3-M2: When Revision 1 succeeded durably (`durable_fallback = Some(Rev 1)`) and a coalesced
        // Revision 2 save failed, desktop MUST mark Revision 1 as the saved baseline (so Rev 2 stays dirty,
        // Undoing once to Rev 1 becomes clean, and Undoing again to Rev 0 becomes dirty vs disk)!
        let rev1_on_disk = app.session.as_ref().unwrap().current_revision();
        assert_eq!(rev1_on_disk, RevisionId(1));
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid_b, &mut app.catalog);
        app.editor
            .handle_text_insert("第二版落盘失败\u{10FFFD}", 1.0, &mut app.catalog);
        let rev2_failed = app
            .editor
            .commit_to_document(app.session.as_mut().unwrap())
            .unwrap();
        assert_eq!(rev2_failed, RevisionId(2));

        let doc_id = app.session.as_ref().unwrap().doc_id;
        let ctx = egui::Context::default();
        let _ = app.save_tx.send(AsyncSaveMessage::Completed {
            doc_id,
            request_seq: 2,
            expected_revision: rev2_failed,
            path: PathBuf::from("WinIme.pdf"),
            result: Err("Font coverage unavailable".to_string()),
            durable_fallback: Some(SaveOutcome {
                doc_id,
                request_seq: 1,
                saved_revision: rev1_on_disk,
                new_fingerprint: FileFingerprint {
                    len: 4096,
                    modified: None,
                },
                bytes_written: 4096,
            }),
            close_after: false,
            open_after: None,
        });
        app.poll_worker_results(&ctx);

        assert!(
            app.session.as_ref().unwrap().is_dirty(),
            "R3-M2 failure: failed Revision 2 must still be dirty relative to durable Revision 1!"
        );
        app.session.as_mut().unwrap().undo();
        assert!(
            !app.session.as_ref().unwrap().is_dirty(),
            "R3-M2 failure: undoing back to durable Revision 1 should be clean!"
        );
        app.session.as_mut().unwrap().undo();
        assert!(
            app.session.as_ref().unwrap().is_dirty(),
            "R3-M2 failure: undoing past durable Revision 1 back to Revision 0 MUST be dirty vs disk!"
        );
    }

    #[test]
    fn test_ui_light_theme_contrast_and_viewport_never_clips_left() {
        // 1. Light Mode `.strong()` text color MUST be dark slate (never `#FFFFFF` white-on-white!)
        let ctx = egui::Context::default();
        let light_tokens = apply_modern_theme(&ctx, ThemePreference::Light);
        assert!(!light_tokens.is_dark);
        let strong_col = ctx.global_style().visuals.strong_text_color();
        assert!(
            (strong_col.r() as u16) < 80
                && (strong_col.g() as u16) < 80
                && (strong_col.b() as u16) < 100,
            "Light Mode bug: strong_text_color() was {:?} (white-on-white invisible buttons/labels!)",
            strong_col
        );

        // 2. Viewport: zooming in around right side and then zooming back out to 52% MUST NOT leave
        // `pan_offset.x < 0` clipping half the page behind the left thumbnail panel!
        let mut vp = ViewportState::default();
        let canvas_size = egui::vec2(2380.0, 1300.0);
        vp.fit_page_width(canvas_size, 595.0);
        vp.zoom_around_screen_point(2.4, egui::pos2(1100.0, 600.0));
        // Now user zooms back out to 52% via toolbar `-` / zoom setter
        vp.zoom = 0.52;
        vp.clamp_pan(canvas_size, 595.0, 842.0);
        assert!(
            vp.pan_offset.x >= 16.0,
            "Viewport bug: page at 52% zoom had negative pan_offset.x={} (clipped behind left sidebar!)",
            vp.pan_offset.x
        );
    }

    #[test]
    fn test_joint_audit_modal_isolation_instant_typing_escape_and_encrypted_save_guard() {
        let mut app = PdfEditorApp::new_headless();
        let elec = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        app.open_pdf_bytes("Normal.pdf".into(), None, elec, None)
            .unwrap();
        let bid = app.session.as_ref().unwrap().blocks_on_page(0)[0].id;

        // 1. U7 + U6: Clicking an untouched paragraph sets caret WITHOUT enabling Undo,
        // and pressing Escape ONCE immediately exits editing!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid, &mut app.catalog);
        app.editor
            .place_caret_from_page_point(pdf_core::geometry::PagePoint::new(80.0, 95.0), false);
        assert!(
            !app.editor.can_undo(),
            "U7 failure: untouched paragraph reported can_undo() == true!"
        );
        app.editor.handle_key_press(
            egui::Key::Escape,
            egui::Modifiers::NONE,
            app.session.as_mut().unwrap(),
            &mut app.catalog,
        );
        assert!(
            !app.editor.is_active(),
            "U6 failure: pressing Escape once after normal caret placement failed to exit editing!"
        );

        // 2. B1: Opening an encrypted PDF fails into `password_modal` -> `has_blocking_modal()` MUST be true!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid, &mut app.catalog);
        let _ = app.open_pdf_bytes("Encrypted.pdf".into(), None, b"%PDF-encrypted".to_vec(), None);
        // Simulate password modal active
        app.password_modal = Some(PasswordModalState {
            display_name: "Encrypted.pdf".into(),
            path: None,
            initial_fingerprint: None,
            raw_bytes: Vec::new(),
            password_input: String::new(),
            error_msg: None,
        });
        assert!(
            app.has_blocking_modal(),
            "B1 failure: active password_modal did not engage blocking modal input isolation!"
        );
        app.password_modal = None;
        app.editor.cancel_draft();

        // 3. M1: Typing on a cold block BEFORE `clean_surface_ready` arrives MUST show provisional backdrop & glyphs immediately!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid, &mut app.catalog);
        assert!(!app.editor.clean_surface_ready);
        app.editor
            .handle_text_insert("零延迟立即可见文字", 1.0, &mut app.catalog);
        assert!(
            app.editor.should_paint_provisional_backdrop_and_glyphs(false),
            "M1 failure: typed text remained invisible while waiting for background clean surface!"
        );
        app.editor.cancel_draft();

        // 4. B5: Saving an unlocked/decrypted PDF back over its original path MUST require confirmation!
        app.was_auto_unlocked = true;
        app.current_file_path = Some(PathBuf::from("SecretContract.pdf"));
        assert!(
            app.requires_unencrypted_overwrite_confirmation(Path::new("SecretContract.pdf")),
            "B5 failure: overwriting an encrypted original PDF with decrypted output did not require confirmation!"
        );
    }

    #[test]
    fn test_r2_desktop_chained_overwrite_modals_stale_scan_params_and_zoom_floor() {
        let mut app = PdfEditorApp::new_headless();
        let elec = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        app.open_pdf_bytes(
            "超长文件名用于验证顶部标题栏截断时不会丢失已解密与未保存圆点标记合同文档测试.pdf".into(),
            Some(PathBuf::from("SignedAndEncrypted.pdf")),
            elec,
            None,
        )
        .unwrap();

        // 1. R2-U1: Zooming out from 10% via `step_zoom_out()` (`−` button) MUST reduce zoom below 10%, never jump up to 35%!
        app.viewport.zoom = 0.10;
        app.step_zoom_out();
        assert!(
            app.viewport.zoom < 0.095,
            "R2-U1 failure: zooming out from 10% via − button jumped to {}!",
            app.viewport.zoom
        );

        // 2. R2-U3: Long document titles MUST preserve `[已解密]` and `•` indicators after truncation!
        app.was_auto_unlocked = true;
        let bid0 = app.session.as_ref().unwrap().blocks_on_page(0)[0].id;
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid0, &mut app.catalog);
        app.editor
            .handle_text_insert("x", 1.0, &mut app.catalog);
        let top_title = app.format_top_bar_title();
        assert!(
            top_title.contains("[已解密]") && top_title.contains('•'),
            "R2-U3 failure: truncated title lost `[已解密]` or dirty `•` indicator: {top_title}"
        );
        app.editor.cancel_draft();

        // 3. R2-B2: Document that is BOTH encrypted AND digitally signed MUST require BOTH confirmations (including case-insensitive Windows paths)!
        app.has_digital_signature = true;
        let dest = PathBuf::from("signedandencrypted.PDF");
        assert!(app.requires_unencrypted_overwrite_confirmation(&dest));
        app.confirmed_decrypted_overwrite = true;
        assert!(
            app.requires_signature_overwrite_confirmation(&dest),
            "R2-B2 failure: accepting encryption overwrite bypassed digital-signature overwrite confirmation!"
        );

        // 4. R2-M1: Stale `CleanEditingSurface` completion with outdated `scan_params_hash` MUST be rejected,
        // matching hash accepted, and `perform_undo()` restoring previous scan params MUST invalidate mismatched surface!
        let bid = app.session.as_ref().unwrap().blocks_on_page(0)[0].id;
        let rev = app.session.as_ref().unwrap().current_revision();
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), bid, &mut app.catalog);
        app.editor.engine = BlockEngineKind::ScannedImage;
        let old_params = app.editor.draft_scan_params;
        let old_hash = hash_scan_repair_params(&old_params);
        let new_params = ScanRepairParams {
            mask_dilation_px: 6,
            protect_lines: !old_params.protect_lines,
            ..old_params
        };
        app.editor.apply_toolbar_action(
            crate::floating_toolbar::ToolbarAction::UpdateScanParams(new_params),
            app.session.as_mut().unwrap(),
            &mut app.catalog,
        );
        let new_hash = hash_scan_repair_params(&new_params);
        let ctx = egui::Context::default();
        let dummy = egui::ColorImage::filled([8, 8], egui::Color32::WHITE);
        let stale_tex = ctx.load_texture("stale_scan", dummy.clone(), egui::TextureOptions::LINEAR);
        app.store_clean_surface_texture_checked(bid, rev, 72_000, old_hash, stale_tex);
        assert!(
            app.active_clean_surface.is_none(),
            "R2-M1 failure: stale CleanEditingSurface with outdated scan_params_hash overwrote active surface!"
        );
        let fresh_tex = ctx.load_texture("fresh_scan", dummy, egui::TextureOptions::LINEAR);
        app.store_clean_surface_texture_checked(bid, rev, 72_000, new_hash, fresh_tex);
        assert!(app.has_pinned_clean_surface_for_active_block());
        app.perform_undo();
        assert_eq!(app.editor.draft_scan_params, old_params);
        assert!(
            !app.has_pinned_clean_surface_for_active_block(),
            "R2-M1 failure: undo_draft restored scan params without invalidating mismatched clean surface!"
        );
        app.editor.cancel_draft();

        // 5. R2-M3 & M3: In-flight PNG export MUST block immediate window close even if `allow_verified_close == true`!
        app.allow_verified_close = true;
        app.inflight_png_exports.store(1, Ordering::SeqCst);
        assert_eq!(
            app.evaluate_close_request(false),
            CloseDecision::WaitInflightSave,
            "M3 regression: allow_verified_close bypassed active PNG export protection!"
        );
        app.inflight_png_exports.store(0, Ordering::SeqCst);
        app.allow_verified_close = false;
        // N1: Use platform-native temp_dir child instead of Windows-only `Z:\...` path!
        let bad_png_dest = std::env::temp_dir()
            .join(format!("pdf_editor_nonexistent_dir_r2_m3_{}", std::process::id()))
            .join("out.png");
        assert!(atomic_write_bytes_to_path(&bad_png_dest, b"PNGDATA").is_err());

        // 6. R2-M4: Password dialog MUST preserve initial on-disk fingerprint captured when bytes were first read!
        let tmp_dir = std::env::temp_dir().join(format!("pdf_r2_m4_{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp_dir);
        let pw_pdf_path = tmp_dir.join("pw_race.pdf");
        let mut pw_doc = lopdf::Document::load_mem(
            &crate::samples::generate_electronic_contract_sample(&mut app.catalog),
        )
        .unwrap();
        pw_doc.trailer.set(
            "ID",
            vec![
                lopdf::Object::String(b"abcdef0123456789".to_vec(), lopdf::StringFormat::Literal),
                lopdf::Object::String(b"abcdef0123456789".to_vec(), lopdf::StringFormat::Literal),
            ],
        );
        let pw_enc = lopdf::EncryptionState::try_from(lopdf::EncryptionVersion::V2 {
            document: &pw_doc,
            owner_password: "owner-pw",
            user_password: "user-pw",
            key_length: 128,
            permissions: lopdf::Permissions::PRINTABLE,
        })
        .unwrap();
        pw_doc.encrypt(&pw_enc).unwrap();
        let mut pw_bytes = Vec::new();
        pw_doc.save_to(&mut pw_bytes).unwrap();
        fs::write(&pw_pdf_path, &pw_bytes).unwrap();
        let orig_fp = FileFingerprint::from_path(&pw_pdf_path).unwrap();

        assert!(app.open_pdf_from_disk(&pw_pdf_path).is_err());
        assert!(app.password_modal.is_some());
        // External modification happens while password dialog is open!
        let mut newer_disk = pw_bytes.clone();
        newer_disk.extend_from_slice(b"\n% externally appended revision\n");
        fs::write(&pw_pdf_path, &newer_disk).unwrap();
        let newer_fp = FileFingerprint::from_path(&pw_pdf_path).unwrap();
        assert_ne!(orig_fp, newer_fp);

        // User submits password for the originally read bytes
        app.password_modal.as_mut().unwrap().password_input = "user-pw".to_string();
        app.submit_password_modal().unwrap();
        let captured_baseline = app.file_baseline;
        let _ = fs::remove_dir_all(&tmp_dir);
        assert_eq!(
            captured_baseline,
            Some(orig_fp),
            "R2-M4 failure: password dialog captured newer external disk fingerprint {:?} instead of original read fingerprint {:?}!",
            captured_baseline,
            orig_fp
        );

        // 6b. R2-M2: Full UI frame while `password_modal` is active MUST ignore dropped files and keystrokes!
        app.password_modal = Some(PasswordModalState {
            display_name: "ModalGuard.pdf".into(),
            path: None,
            initial_fingerprint: None,
            raw_bytes: Vec::new(),
            password_input: String::new(),
            error_msg: None,
        });
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            self_render_modals_only_or_full_ui(&mut app, ui);
        });
        app.handle_dropped_file_path(PathBuf::from("IntruderDrop.pdf"));
        assert!(
            app.pending_open_modal.is_none() && app.document_title != "IntruderDrop.pdf",
            "R2-M2 failure: dropped file bypassed active password modal!"
        );
        app.password_modal = None;

        // 7. R2-M7: Multiline manual OCR font size estimator on a 45pt box with 3 lines of ~12pt height MUST estimate <= 13.5pt (not 20pt)!
        let est_3line_fs =
            crate::scheduler::estimate_ocr_font_size_pt(45.0, &[12.0, 11.8, 12.2]);
        assert!(
            est_3line_fs <= 13.5,
            "R2-M7 failure: 3-line 45pt OCR box estimated oversized font {}pt instead of ~10..12pt!",
            est_3line_fs
        );

        // 8. R2-U2: Soft-wrap boundary caret affinity MUST distinguish End of line 0 vs Home of line 1!
        app.editor.begin_provisional_insert(
            0,
            RectPt::new(80.0, 100.0, 150.0, 180.0),
            &mut app.catalog,
        );
        app.editor.handle_text_insert(
            "这是一段会自动软换行到第二行的中文测试文字内容",
            1.0,
            &mut app.catalog,
        );
        assert!(
            app.editor.current_layout().unwrap().lines.len() >= 2,
            "Expected soft-wrapped multiline layout"
        );
        // Move to start, then press End -> should stay visually on line 0 (`line_index == 0`)!
        app.editor.caret_byte = 0;
        app.editor.handle_key_press(
            egui::Key::End,
            egui::Modifiers::NONE,
            app.session.as_mut().unwrap(),
            &mut app.catalog,
        );
        assert_eq!(
            app.editor.current_caret_stop().line_index,
            0,
            "R2-U2 failure: pressing End on soft-wrapped line 0 jumped caret visually to line 1!"
        );
    }

    fn self_render_modals_only_or_full_ui(app: &mut PdfEditorApp, ui: &mut egui::Ui) {
        app.render_workspace_ui(ui);
    }

    #[test]
    fn test_r3_full_production_panel_layout_and_native_revision_clean_surface() {
        let mut app = PdfEditorApp::new_headless();
        let ctx = egui::Context::default();

        let make_raw_input = |w: f32, h: f32| -> egui::RawInput {
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                ..Default::default()
            }
        };

        // 1. Welcome screen render pass at 1360x900
        let _ = ctx.run_ui(make_raw_input(1360.0, 900.0), |ui| {
            app.render_workspace_ui(ui);
        });

        // 2. Open electronic PDF and verify CentralPanel receives real non-collapsed height at 1360x900 & 900x620!
        let elec = crate::samples::generate_electronic_contract_sample(&mut app.catalog);
        app.open_pdf_bytes("LayoutVerify.pdf".into(), None, elec, None)
            .unwrap();
        let _ = ctx.run_ui(make_raw_input(1360.0, 900.0), |ui| {
            app.render_workspace_ui(ui);
        });
        assert!(
            app.last_canvas_size.x > 800.0 && app.last_canvas_size.y > 700.0,
            "R3-B1 failure: CentralPanel canvas collapsed at 1360x900! last_canvas_size={:?}",
            app.last_canvas_size
        );
        assert!(
            !app.viewport.needs_initial_fit,
            "R3-B1 failure: initial page fit never ran because canvas height collapsed!"
        );

        // Toggle thumbnail rail & test 900x620 + active modal + dismissed modal
        app.prefs.show_thumbnails = false;
        app.password_modal = Some(PasswordModalState {
            display_name: "Locked.pdf".into(),
            path: None,
            initial_fingerprint: None,
            raw_bytes: Vec::new(),
            password_input: String::new(),
            error_msg: None,
        });
        let _ = ctx.run_ui(make_raw_input(900.0, 620.0), |ui| {
            app.render_workspace_ui(ui);
        });
        assert!(
            app.last_canvas_size.x > 700.0 && app.last_canvas_size.y > 450.0,
            "R3-B1 failure: CentralPanel canvas collapsed at 900x620 with modal! last_canvas_size={:?}",
            app.last_canvas_size
        );
        app.password_modal = None;
        app.prefs.show_thumbnails = true;
        let _ = ctx.run_ui(make_raw_input(900.0, 620.0), |ui| {
            app.render_workspace_ui(ui);
        });
        assert!(
            app.last_canvas_size.x > 500.0 && app.last_canvas_size.y > 450.0,
            "R3-B1 failure: CentralPanel canvas collapsed at 900x620 after modal dismissed! last_canvas_size={:?}",
            app.last_canvas_size
        );

        // 3. R3-M1: Native vector block active across `on_revision_changed()` MUST keep `expected_scan_params_hash == 0`
        // and accept its regenerated clean surface texture (never discarding it due to non-zero scan hash)!
        let native_bid = app.session.as_ref().unwrap().blocks_on_page(0)[0].id;
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), native_bid, &mut app.catalog);
        assert_eq!(app.editor.engine, BlockEngineKind::NativeVector);
        app.on_revision_changed();
        let rev = app.session.as_ref().unwrap().current_revision();
        let dpi_milli = app.current_dpi_bucket(app.last_pixels_per_point);
        let dummy = egui::ColorImage::filled([8, 8], egui::Color32::WHITE);
        let tex = ctx.load_texture("native_clean", dummy, egui::TextureOptions::LINEAR);
        let (_, req_hash) =
            app.compute_clean_surface_scan_hash(native_bid, Some(app.editor.draft_scan_params));
        assert_eq!(
            req_hash, 0,
            "R3-M1 failure: NativeVector block produced non-zero scan_params_hash {req_hash}!"
        );
        app.store_clean_surface_texture_checked(native_bid, rev, dpi_milli, req_hash, tex);
        assert!(
            app.has_pinned_clean_surface_for_active_block(),
            "R3-M1 failure: native vector clean surface was rejected after on_revision_changed()!"
        );

        // 4. AI Font Settings modal isolation, legacy preferences backward-compat, & stale async AI patch rejection!
        let legacy_json = r#"{"recent_files":[],"record_recent":true,"dismissed_first_open_hint":false,"show_thumbnails":true,"theme_name":"dark"}"#;
        let parsed_legacy: UserPreferences = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed_legacy.ai_font_provider.kind, AiFontProviderKind::Disabled);

        app.show_ai_settings_modal = true;
        assert!(app.has_blocking_modal());
        let _ = ctx.run_ui(make_raw_input(1100.0, 760.0), |ui| {
            app.render_workspace_ui(ui);
        });
        assert!(
            app.last_canvas_size.x > 600.0 && app.last_canvas_size.y > 500.0,
            "AI settings modal must preserve CentralPanel layout height!"
        );
        app.show_ai_settings_modal = false;

        // Stale async AI completion arriving after user modified block text MUST NOT overwrite newer text!
        app.editor
            .handle_text_insert("【后续又改了新字】", 2.0, &mut app.catalog);
        let doc_id = app.session.as_ref().unwrap().doc_id;
        let cur_rev_for_stale = app.session.as_ref().unwrap().current_revision();
        let cur_ver_for_stale = app
            .session
            .as_ref()
            .unwrap()
            .block(native_bid)
            .unwrap()
            .version;
        let _ = app.ai_tx.send(AsyncAiSynthMessage::Completed {
            doc_id,
            request_gen: app.ai_synth_generation,
            expected_revision: cur_rev_for_stale,
            expected_block_version: cur_ver_for_stale,
            expected_editor_mutation: 0,
            block_id: native_bid,
            expected_plain_text: "旧版已被覆盖的文本".into(),
            result: Ok(SynthesizedScanPatch {
                for_plain_text: "旧版已被覆盖的文本".into(),
                width: 8,
                height: 8,
                rgba_pixels: Arc::from(vec![255u8; 8 * 8 * 4].into_boxed_slice()),
                provider_label: "LocalAI".into(),
            }),
        });
        app.poll_worker_results(&ctx);
        assert!(
            app.editor.draft_synthesized_patch.is_none()
                && app
                    .session
                    .as_ref()
                    .unwrap()
                    .block(native_bid)
                    .unwrap()
                    .synthesized_patch
                    .is_none(),
            "Stale AI synthesis completion overwrote block after user changed text!"
        );

        // 5. M1, M2 & M3 Codex Review Regressions:
        //    - M2: Adjusting foreground optical scan params clears active draft AI patch
        //    - M3: Formatting an AI-patched block commits in strictly ONE atomic revision (not two)
        //    - M1: Geometry-only Undo while AI synthesis is in-flight rejects stale patch & preserves Redo stack!
        use pdf_core::document::{ColorRgba, RichSpan, TextAlignment};

        let scan_rect = RectPt::new(50.0, 90.0, 210.0, 118.0);
        let scan_geom = ParagraphGeometry::from_page_rect(scan_rect);
        let scan_content = BlockContent::Text {
            spans: vec![RichSpan {
                text: "NV-2024-8891".into(),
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
        let scan_bid = app
            .session
            .as_mut()
            .unwrap()
            .register_unedited_scan_region_block(EditableBlock {
                id: BlockId(0),
                engine: BlockEngineKind::ScannedImage,
                capability: EditCapability::ScanEditable,
                source: SourceAnchor::ScanRegion {
                    page_index: 0,
                    original_bounds: scan_rect,
                    hidden_ocr_glyph_ids: vec![],
                    ocr_confidence: 0.98,
                },
                original_content: scan_content.clone(),
                original_geometry: scan_geom,
                current: scan_content,
                geometry: scan_geom,
                scan_params: ScanRepairParams::default(),
                synthesized_patch: None,
                z_order: 0,
                dirty: false,
                version: 0,
            });
        let sample_patch = SynthesizedScanPatch {
            for_plain_text: "NV-2024-8891".into(),
            width: 24,
            height: 10,
            rgba_pixels: Arc::from(vec![220u8; 24 * 10 * 4].into_boxed_slice()),
            provider_label: "LocalAI".into(),
        };
        app.session
            .as_mut()
            .unwrap()
            .commit_block_synthesized_patch(scan_bid, Some(sample_patch.clone()));

        // M2: Foreground optical adjustment (`stroke_weight_delta`) must clear `draft_synthesized_patch`!
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), scan_bid, &mut app.catalog);
        assert!(app.editor.active_draft_synthesized_patch().is_some());
        let mut opt_params = app.editor.draft_scan_params;
        opt_params.stroke_weight_delta = 0.45;
        app.editor.apply_toolbar_action(
            crate::floating_toolbar::ToolbarAction::UpdateScanParams(opt_params),
            app.session.as_mut().unwrap(),
            &mut app.catalog,
        );
        assert!(
            app.editor.active_draft_synthesized_patch().is_none(),
            "M2 regression: foreground optical adjustment left AI bitmap active!"
        );
        app.editor.cancel_draft();

        // M3: Changing font color on an AI-patched block and committing must create strictly ONE revision!
        let rev_before_fmt = app.session.as_ref().unwrap().current_revision();
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), scan_bid, &mut app.catalog);
        app.editor.apply_toolbar_action(
            crate::floating_toolbar::ToolbarAction::SetColor(ColorRgba::rgb(180, 25, 25)),
            app.session.as_mut().unwrap(),
            &mut app.catalog,
        );
        app.editor
            .commit_to_document(app.session.as_mut().unwrap());
        let rev_after_fmt = app.session.as_ref().unwrap().current_revision();
        assert_eq!(
            rev_after_fmt.0,
            rev_before_fmt.0 + 1,
            "M3 regression: formatting AI-patched block pushed {} revisions instead of 1!",
            rev_after_fmt.0 - rev_before_fmt.0
        );

        // M1: Move geometry (plain text unchanged!) -> Undo -> stale AI completion arrives -> MUST reject & preserve Redo!
        let moved_geom = ParagraphGeometry::from_page_rect(RectPt::new(80.0, 120.0, 240.0, 148.0));
        let cur_content = app
            .session
            .as_ref()
            .unwrap()
            .block(scan_bid)
            .unwrap()
            .current
            .clone();
        app.session
            .as_mut()
            .unwrap()
            .commit_block_edit(scan_bid, cur_content, moved_geom, None);
        app.on_revision_changed();
        let scan_doc_id = app.session.as_ref().unwrap().doc_id;
        let pre_undo_gen = app.ai_synth_generation;
        let pre_undo_rev = app.session.as_ref().unwrap().current_revision();
        let pre_undo_ver = app
            .session
            .as_ref()
            .unwrap()
            .block(scan_bid)
            .unwrap()
            .version;
        let pre_undo_mut = app.editor.mutation_counter;
        app.perform_undo();
        assert!(app.session.as_ref().unwrap().can_redo());

        let _ = app.ai_tx.send(AsyncAiSynthMessage::Completed {
            doc_id: scan_doc_id,
            request_gen: pre_undo_gen,
            expected_revision: pre_undo_rev,
            expected_block_version: pre_undo_ver,
            expected_editor_mutation: pre_undo_mut,
            block_id: scan_bid,
            expected_plain_text: "NV-2024-8891".into(),
            result: Ok(sample_patch),
        });
        app.poll_worker_results(&ctx);
        assert!(
            app.session.as_ref().unwrap().can_redo(),
            "M1 regression: stale AI synthesis completion after geometry Undo truncated Redo history!"
        );
        assert!(
            app.session
                .as_ref()
                .unwrap()
                .block(scan_bid)
                .unwrap()
                .synthesized_patch
                .is_none(),
            "M1 regression: stale AI synthesis completion attached patch to undone revision!"
        );

        // 6. R2-M3: Draft-level A -> B -> Ctrl+Z (back to A, zero document revision change!) MUST
        // reject an obsolete in-flight AI completion dispatched before the draft edits!
        let sample_patch_r2 = SynthesizedScanPatch {
            for_plain_text: "NV-2024-8891".into(),
            width: 24,
            height: 10,
            rgba_pixels: Arc::from(vec![210u8; 24 * 10 * 4].into_boxed_slice()),
            provider_label: "LocalAI".into(),
        };
        let pre_draft_gen = app.ai_synth_generation;
        let pre_draft_rev = app.session.as_ref().unwrap().current_revision();
        let pre_draft_ver = app
            .session
            .as_ref()
            .unwrap()
            .block(scan_bid)
            .unwrap()
            .version;
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), scan_bid, &mut app.catalog);
        let pre_draft_mut = app.editor.mutation_counter;
        app.editor
            .handle_text_insert("X", 10.0, &mut app.catalog);
        assert_ne!(app.editor.draft_plain_text(), "NV-2024-8891");
        app.perform_undo(); // Draft-level undo restores "NV-2024-8891" without changing document revision!
        assert_eq!(app.editor.draft_plain_text(), "NV-2024-8891");

        let _ = app.ai_tx.send(AsyncAiSynthMessage::Completed {
            doc_id: scan_doc_id,
            request_gen: pre_draft_gen,
            expected_revision: pre_draft_rev,
            expected_block_version: pre_draft_ver,
            expected_editor_mutation: pre_draft_mut,
            block_id: scan_bid,
            expected_plain_text: "NV-2024-8891".into(),
            result: Ok(sample_patch_r2.clone()),
        });
        app.poll_worker_results(&ctx);
        assert!(
            app.editor.draft_synthesized_patch.is_none()
                && app
                    .session
                    .as_ref()
                    .unwrap()
                    .block(scan_bid)
                    .unwrap()
                    .synthesized_patch
                    .is_none(),
            "R2-M3 regression: draft A -> B -> Undo -> A accepted an obsolete in-flight AI completion!"
        );

        // Also verify R2-M3 valid completion while an unchanged editor IS reopened:
        // incoming patch MUST record a draft undo checkpoint so Ctrl+Z inside the editor undoes it!
        app.editor.cancel_draft();
        app.editor
            .begin_editing(app.session.as_ref().unwrap(), scan_bid, &mut app.catalog);
        let valid_mut = app.editor.mutation_counter;
        let _ = app.ai_tx.send(AsyncAiSynthMessage::Completed {
            doc_id: scan_doc_id,
            request_gen: app.ai_synth_generation,
            expected_revision: app.session.as_ref().unwrap().current_revision(),
            expected_block_version: app
                .session
                .as_ref()
                .unwrap()
                .block(scan_bid)
                .unwrap()
                .version,
            expected_editor_mutation: valid_mut,
            block_id: scan_bid,
            expected_plain_text: "NV-2024-8891".into(),
            result: Ok(sample_patch_r2),
        });
        app.poll_worker_results(&ctx);
        assert!(app.editor.active_draft_synthesized_patch().is_some());
        app.perform_undo();
        assert!(
            app.editor.active_draft_synthesized_patch().is_none(),
            "R2-M3 regression: Ctrl+Z inside reopened active editor did not undo incoming AI patch!"
        );

        // 7. R2-M4 & R2-M5: Enabling `prefer_same_page_glyphs` MUST NOT perform synchronous full-page PDF rendering on the UI thread,
        // and advancing `PageGlyphAtlas.generation` MUST invalidate `ParagraphEditor` texture cache!
        let mut reuse_params = app.editor.draft_scan_params;
        reuse_params.prefer_same_page_glyphs = true;
        app.editor.apply_toolbar_action(
            crate::floating_toolbar::ToolbarAction::UpdateScanParams(reuse_params),
            app.session.as_mut().unwrap(),
            &mut app.catalog,
        );
        // Trigger provisional backdrop + live glyph rendering so `preview_tex` is populated
        app.editor
            .handle_text_insert("0", 12.0, &mut app.catalog);
        app.cached_page_glyph_atlases.clear();
        let _ = ctx.run_ui(make_raw_input(1100.0, 760.0), |ui| {
            app.render_workspace_ui(ui);
        });
        assert!(
            app.cached_page_glyph_atlases.is_empty(),
            "R2-M5 regression: render_workspace_ui synchronously rendered full PDF page on the UI thread!"
        );
        let hash_before_atlas = app
            .editor
            .current_preview_texture_hash()
            .expect("Expected live preview texture hash");

        // Install atlas generation 1 matching current `ocr_atlas_generation()`
        let cur_atlas_gen = app.session.as_ref().unwrap().ocr_atlas_generation();
        let mut atlas_g1 = pdf_core::scan::PageGlyphAtlas::default();
        atlas_g1.generation = cur_atlas_gen;
        app.cached_page_glyph_atlases
            .push(((scan_doc_id, 0, cur_atlas_gen), atlas_g1));
        let _ = ctx.run_ui(make_raw_input(1100.0, 760.0), |ui| {
            app.render_workspace_ui(ui);
        });
        let hash_gen1 = app.editor.current_preview_texture_hash().unwrap();
        assert_ne!(
            hash_gen1, hash_before_atlas,
            "R2-M4 regression: installing atlas generation 1 did not change paragraph texture hash!"
        );

        // Simulate new OCR blocks arriving (bumping `ocr_atlas_generation()`) and installing updated atlas generation 2
        // while keeping `ParagraphEditor` layout completely untouched!
        app.session
            .as_mut()
            .unwrap()
            .populate_detected_scan_blocks(0, Vec::new(), app.editor.active_block);
        let next_atlas_gen = app.session.as_ref().unwrap().ocr_atlas_generation();
        assert!(next_atlas_gen > cur_atlas_gen);
        let mut atlas_g2 = pdf_core::scan::PageGlyphAtlas::default();
        atlas_g2.generation = next_atlas_gen;
        app.cached_page_glyph_atlases
            .push(((scan_doc_id, 0, next_atlas_gen), atlas_g2));
        let _ = ctx.run_ui(make_raw_input(1100.0, 760.0), |ui| {
            app.render_workspace_ui(ui);
        });
        let hash_gen2 = app.editor.current_preview_texture_hash().unwrap();
        assert_ne!(
            hash_gen2, hash_gen1,
            "R2-M4 regression: advancing PageGlyphAtlas generation did not invalidate paragraph preview texture!"
        );

        // 8. M7: Long narrow 12,000 x 300 pt page MUST clamp DPI to stay within GPU single-axis texture limit (<= 8192 px)!
        app.last_max_texture_side = 8192;
        app.page_specs = vec![PageBoxSpec {
            media_box: RectPt::new(0.0, 0.0, 12_000.0, 300.0),
            crop_box: None,
            rotation: PageRotation::Deg0,
            user_unit: 1.0,
        }];
        let safe_dpi_milli = app.safe_dpi_milli_for_page(0, 72.0, 28 * 1024 * 1024);
        let px_w = (12_000.0 * (safe_dpi_milli as f64 / 1000.0) / 72.0).ceil();
        assert!(
            px_w <= 8192.0,
            "M7 regression: 12,000 x 300 pt page DPI {safe_dpi_milli} mDPI produced width {px_w}px > 8192!"
        );

        // 9. M10: Rapid consecutive `RegionOcr` jobs MUST remain fresh across intervening document revisions!
        let reg_key = JobKey {
            doc_id: scan_doc_id,
            revision: RevisionId(0),
            page_index: 0,
            generation: app.generation,
            kind: JobKind::RegionOcr {
                region_hash: 42,
                session_token: 1,
            },
        };
        let active_view = ActiveViewIdentity {
            doc_id: scan_doc_id,
            revision: RevisionId(99),
            min_generation: app.generation,
        };
        assert!(
            crate::scheduler::is_job_result_fresh(&reg_key, &active_view),
            "M10 regression: user-requested RegionOcr job was treated as stale after unrelated revision bump!"
        );

        // 10. Pending region mutation MUST block Save-and-Close continuation until settled!
        app.inflight_region_jobs.insert(reg_key);
        app.allow_verified_close = true;
        assert_eq!(
            app.evaluate_close_request(false),
            CloseDecision::WaitInflightSave,
            "Pending RegionOcr/Erase job must prevent premature close!"
        );
        app.inflight_region_jobs.remove(&reg_key);
        app.allow_verified_close = false;
    }
}
