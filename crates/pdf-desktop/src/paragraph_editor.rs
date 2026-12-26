use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use eframe::egui;
use pdf_core::document::{
    BlockContent, BlockEngineKind, BlockId, ColorRgba, DocumentSession, RevisionId, RichSpan,
    ScanRepairParams, SourceAnchor, SynthesizedScanPatch, TextAlignment,
};
use pdf_core::geometry::{PagePoint, PageViewportTransform, ParagraphGeometry, RectPt};
use pdf_core::scan::{clamp_paragraph_raster_dpi, rasterize_layout_with_optics};
use pdf_core::typography::{
    CaretAffinity, CaretNavigator, CaretStop, FontCatalog, FontMatchResult, ParagraphLayout,
    ParagraphLayoutMode,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::floating_toolbar::ToolbarAction;
use crate::ime::{build_egui_ime_output, classify_key_during_editing, ImeCompositionState, KeyFilterDecision};
use crate::theme::ThemeTokens;
use crate::viewport::ViewportState;

const TYPING_UNDO_BURST_SEC: f64 = 0.60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorSessionPhase {
    Idle,
    Editing,
    Composing,
    Resizing,
    ToolbarInteraction,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PendingImeTransition {
    CommitDraft,
    SwitchToBlock {
        block_id: BlockId,
        caret_pt: PagePoint,
    },
    ProvisionalInsert {
        page_index: u32,
        rect: RectPt,
    },
}

#[derive(Debug, Clone)]
struct DraftUndoSnapshot {
    spans: Vec<RichSpan>,
    line_height_factor: f64,
    alignment: TextAlignment,
    auto_shrink: bool,
    geometry: ParagraphGeometry,
    scan_params: ScanRepairParams,
    synthesized_patch: Option<SynthesizedScanPatch>,
    caret_byte: usize,
    caret_affinity: CaretAffinity,
    selection_anchor_byte: Option<usize>,
    layout_mode: ParagraphLayoutMode,
}

pub struct ParagraphEditingSession {
    pub phase: EditorSessionPhase,
    pub active_block: Option<BlockId>,
    pub provisional_insert_page: Option<u32>,
    pub page_index: u32,
    pub engine: BlockEngineKind,
    pub clean_surface_ready: bool,
    pub actively_typing: bool,
    pub ime: ImeCompositionState,
    pub caret_byte: usize,
    pub caret_affinity: CaretAffinity,
    pub selection_anchor_byte: Option<usize>,
    pub layout_mode: ParagraphLayoutMode,
    pub draft_spans: Vec<RichSpan>,
    pub draft_line_height: f64,
    pub draft_alignment: TextAlignment,
    pub draft_auto_shrink: bool,
    pub draft_geometry: ParagraphGeometry,
    pub original_page_bounds: RectPt,
    pub draft_scan_params: ScanRepairParams,
    pub draft_synthesized_patch: Option<SynthesizedScanPatch>,
    pub ocr_confidence: Option<f32>,
    pub font_match: Option<FontMatchResult>,
    pub pending_ime_transition: Option<PendingImeTransition>,
    ime_commit_resolved_pending: bool,
    source_original_quads: Option<Vec<(String, RectPt)>>,
    layout_generation: u64,
    cached_plain_text: String,
    cached_layout: Option<ParagraphLayout>,
    undo_stack: Vec<DraftUndoSnapshot>,
    redo_stack: Vec<DraftUndoSnapshot>,
    last_typing_burst_sec: Option<f64>,
    preview_tex: Option<(u64, f64, egui::TextureHandle)>,
    /// Monotonic counter incremented on every draft mutation, undo, and redo — never restored
    /// from snapshots so A -> B -> Undo -> A invalidates stale background jobs (fixes R2-M3).
    pub mutation_counter: u64,
}

impl Default for ParagraphEditingSession {
    fn default() -> Self {
        Self {
            phase: EditorSessionPhase::Idle,
            active_block: None,
            provisional_insert_page: None,
            page_index: 0,
            engine: BlockEngineKind::NativeVector,
            clean_surface_ready: false,
            actively_typing: false,
            ime: ImeCompositionState::default(),
            caret_byte: 0,
            caret_affinity: CaretAffinity::Trailing,
            selection_anchor_byte: None,
            layout_mode: ParagraphLayoutMode::OriginalPreserved,
            draft_spans: Vec::new(),
            draft_line_height: 1.35,
            draft_alignment: TextAlignment::Left,
            draft_auto_shrink: false,
            draft_geometry: ParagraphGeometry::from_page_rect(RectPt::new(0.0, 0.0, 120.0, 24.0)),
            original_page_bounds: RectPt::new(0.0, 0.0, 120.0, 24.0),
            draft_scan_params: ScanRepairParams::default(),
            draft_synthesized_patch: None,
            ocr_confidence: None,
            font_match: None,
            pending_ime_transition: None,
            ime_commit_resolved_pending: false,
            source_original_quads: None,
            layout_generation: 0,
            cached_plain_text: String::new(),
            cached_layout: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_typing_burst_sec: None,
            preview_tex: None,
            mutation_counter: 0,
        }
    }
}

impl ParagraphEditingSession {
    pub fn is_active(&self) -> bool {
        (self.active_block.is_some() || self.provisional_insert_page.is_some())
            && self.phase != EditorSessionPhase::Idle
    }

    /// Starts a provisional blank-page paragraph insertion without committing an empty revision to
    /// `DocumentSession` yet (so cancelling an empty insert never calls `doc.undo()` — fixes M7!).
    pub fn begin_provisional_insert(
        &mut self,
        page_index: u32,
        rect: RectPt,
        catalog: &mut FontCatalog,
    ) {
        let matched = catalog.match_pdf_font("Microsoft YaHei", false, false, "中");
        self.phase = EditorSessionPhase::Editing;
        self.active_block = None;
        self.provisional_insert_page = Some(page_index);
        self.page_index = page_index;
        self.engine = BlockEngineKind::NativeVector;
        self.clean_surface_ready = true;
        self.actively_typing = false;
        self.ime.clear();
        self.layout_mode = ParagraphLayoutMode::EditedReflow;
        self.draft_spans = vec![RichSpan {
            text: String::new(),
            font_family: matched.family_name.clone(),
            font_size_pt: 12.0,
            color: ColorRgba::rgb(20, 24, 30),
            bold: false,
            italic: false,
        }];
        self.draft_line_height = 1.35;
        self.draft_alignment = TextAlignment::Left;
        self.draft_auto_shrink = false;
        self.draft_geometry = ParagraphGeometry::from_page_rect(rect);
        self.original_page_bounds = rect;
        self.draft_scan_params = ScanRepairParams::default();
        self.draft_synthesized_patch = None;
        self.ocr_confidence = None;
        self.font_match = Some(matched);
        self.pending_ime_transition = None;
        self.ime_commit_resolved_pending = false;
        self.source_original_quads = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.last_typing_burst_sec = None;
        self.preview_tex = None;
        self.rebuild_layout(catalog);
        self.caret_byte = 0;
        self.caret_affinity = CaretAffinity::Trailing;
        self.selection_anchor_byte = None;
    }

    pub fn begin_editing(
        &mut self,
        doc: &DocumentSession,
        block_id: BlockId,
        catalog: &mut FontCatalog,
    ) {
        let Some(blk) = doc.block(block_id) else {
            return;
        };

        let (spans, lh, align, shrink) = match &blk.current {
            BlockContent::Text {
                spans,
                line_height_factor,
                alignment,
                auto_shrink,
            } => (spans.clone(), *line_height_factor, *alignment, *auto_shrink),
            BlockContent::Deleted => (
                vec![RichSpan {
                    text: String::new(),
                    font_family: "SimSun".to_string(),
                    font_size_pt: 11.5,
                    color: ColorRgba::BLACK,
                    bold: false,
                    italic: false,
                }],
                1.35,
                TextAlignment::Left,
                false,
            ),
        };

        let is_inserted = matches!(blk.source, SourceAnchor::Inserted { .. });
        let ocr_conf = match &blk.source {
            SourceAnchor::ScanRegion { ocr_confidence, .. } => Some(*ocr_confidence),
            _ => None,
        };
        let (source_ps, orig_quads) = match &blk.source {
            SourceAnchor::NativeGlyphs {
                source_font_postscript,
                original_char_quads,
                ..
            } => (
                source_font_postscript.as_str(),
                if !blk.dirty && !original_char_quads.is_empty() {
                    Some(original_char_quads.clone())
                } else {
                    None
                },
            ),
            _ => (
                spans
                    .first()
                    .map(|s| s.font_family.as_str())
                    .unwrap_or("SimSun"),
                None,
            ),
        };

        let sample_txt: String = spans.iter().map(|s| s.text.as_str()).collect();
        let first_bold = spans.first().is_some_and(|s| s.bold);
        let first_italic = spans.first().is_some_and(|s| s.italic);
        let matched = catalog.match_pdf_font(source_ps, first_bold, first_italic, &sample_txt);

        self.phase = EditorSessionPhase::Editing;
        self.active_block = Some(block_id);
        self.provisional_insert_page = None;
        self.page_index = blk.source.page_index();
        self.engine = blk.engine;
        // Net-new inserted blocks have no underlying original glyphs to suppress, so Layer 2 is ready immediately!
        self.clean_surface_ready = is_inserted;
        self.actively_typing = false;
        self.ime.clear();
        self.layout_mode = if blk.dirty || is_inserted {
            ParagraphLayoutMode::EditedReflow
        } else {
            ParagraphLayoutMode::OriginalPreserved
        };
        self.draft_spans = if spans.is_empty() {
            vec![RichSpan {
                text: String::new(),
                font_family: matched.family_name.clone(),
                font_size_pt: 11.5,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }]
        } else {
            spans
        };
        self.draft_line_height = lh;
        self.draft_alignment = align;
        self.draft_auto_shrink = shrink;
        self.draft_geometry = blk.geometry;
        self.original_page_bounds = blk.geometry.page_bounds();
        self.draft_scan_params = blk.scan_params;
        self.draft_synthesized_patch = blk.active_synthesized_patch().cloned();
        self.ocr_confidence = ocr_conf;
        self.font_match = Some(matched);
        self.pending_ime_transition = None;
        self.ime_commit_resolved_pending = false;
        self.source_original_quads = orig_quads;

        self.undo_stack.clear();
        self.redo_stack.clear();
        self.last_typing_burst_sec = None;
        self.preview_tex = None;

        self.rebuild_layout(catalog);
        self.caret_byte = self.cached_plain_text.len();
        self.caret_affinity = CaretAffinity::Trailing;
        self.selection_anchor_byte = None;
    }

    pub fn notify_clean_surface_ready(&mut self, block_id: BlockId) {
        if self.active_block == Some(block_id) {
            self.clean_surface_ready = true;
        }
    }

    pub fn should_paint_replacement_glyphs(&self) -> bool {
        // R2-M10: While in `OriginalPreserved` mode (zero mutations yet) on a block backed by real
        // PDF source glyph quads, keep original crisp Layer 1 pixels visible without reflow jump!
        let uses_live_reflow_layer =
            self.layout_mode == ParagraphLayoutMode::EditedReflow || self.source_original_quads.is_none();
        self.is_active() && self.clean_surface_ready && uses_live_reflow_layer
    }

    /// M1: When the user has begun editing (`EditedReflow`) BEFORE the background `CleanEditingSurface`
    /// arrives (or if clean-surface rendering failed), immediately paint a provisional paper backdrop
    /// + live replacement glyphs so typing has 0 ms visible latency!
    pub fn should_paint_provisional_backdrop_and_glyphs(&self, layer2_painted: bool) -> bool {
        self.is_active()
            && !layer2_painted
            && self.provisional_insert_page.is_none()
            && self.layout_mode == ParagraphLayoutMode::EditedReflow
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn take_ready_ime_transition(&mut self) -> Option<PendingImeTransition> {
        // R3-B1: Only release a queued transition AFTER an actual `ImeEvent::Commit` has resolved
        // the composition — NEVER on Windows winit's preceding `ImeEvent::Preedit { text: "", .. }`!
        if self.ime_commit_resolved_pending && !self.ime.is_composing() {
            self.ime_commit_resolved_pending = false;
            self.pending_ime_transition.take()
        } else {
            None
        }
    }

    pub fn draft_plain_text(&self) -> &str {
        &self.cached_plain_text
    }

    pub fn current_layout(&self) -> Option<&ParagraphLayout> {
        self.cached_layout.as_ref()
    }

    pub fn selected_byte_range(&self) -> Option<Range<usize>> {
        let anchor = self.selection_anchor_byte?;
        if anchor == self.caret_byte {
            None
        } else {
            Some(anchor.min(self.caret_byte)..anchor.max(self.caret_byte))
        }
    }

    pub fn selected_text(&self) -> Option<&str> {
        let r = self.selected_byte_range()?;
        self.cached_plain_text.get(r)
    }

    pub fn active_draft_synthesized_patch(&self) -> Option<&SynthesizedScanPatch> {
        let p = self.draft_synthesized_patch.as_ref()?;
        if !self.cached_plain_text.is_empty() && p.for_plain_text == self.cached_plain_text {
            Some(p)
        } else {
            None
        }
    }

    pub fn invalidate_preview_texture(&mut self) {
        self.preview_tex = None;
    }

    pub fn current_preview_texture_hash(&self) -> Option<u64> {
        self.preview_tex.as_ref().map(|(h, _, _)| *h)
    }

    /// Records a draft undo checkpoint before attaching an asynchronously completed AI patch so
    /// immediate Ctrl+Z inside an active reopened editor undoes the patch cleanly (fixes R2-M3).
    pub fn apply_incoming_synthesized_patch(&mut self, patch: SynthesizedScanPatch) {
        self.undo_stack.push(self.capture_snapshot());
        self.last_typing_burst_sec = None;
        self.redo_stack.clear();
        self.mutation_counter = self.mutation_counter.wrapping_add(1);
        self.draft_synthesized_patch = Some(patch);
        self.preview_tex = None;
    }

    fn capture_snapshot(&self) -> DraftUndoSnapshot {
        DraftUndoSnapshot {
            spans: self.draft_spans.clone(),
            line_height_factor: self.draft_line_height,
            alignment: self.draft_alignment,
            auto_shrink: self.draft_auto_shrink,
            geometry: self.draft_geometry,
            scan_params: self.draft_scan_params,
            synthesized_patch: self.draft_synthesized_patch.clone(),
            caret_byte: self.caret_byte,
            caret_affinity: self.caret_affinity,
            selection_anchor_byte: self.selection_anchor_byte,
            layout_mode: self.layout_mode,
        }
    }

    fn restore_snapshot(&mut self, snap: DraftUndoSnapshot, catalog: &mut FontCatalog) {
        self.mutation_counter = self.mutation_counter.wrapping_add(1);
        self.draft_spans = snap.spans;
        self.draft_line_height = snap.line_height_factor;
        self.draft_alignment = snap.alignment;
        self.draft_auto_shrink = snap.auto_shrink;
        self.draft_geometry = snap.geometry;
        self.draft_scan_params = snap.scan_params;
        self.draft_synthesized_patch = snap.synthesized_patch;
        self.layout_mode = snap.layout_mode;
        self.preview_tex = None;
        self.rebuild_layout(catalog);
        self.caret_byte = snap.caret_byte.min(self.cached_plain_text.len());
        self.caret_affinity = snap.caret_affinity;
        self.selection_anchor_byte = snap
            .selection_anchor_byte
            .map(|a| a.min(self.cached_plain_text.len()));
    }

    fn push_undo_checkpoint(&mut self, typing_time_sec: Option<f64>) {
        let should_push = match (typing_time_sec, self.last_typing_burst_sec) {
            (Some(now), Some(prev)) => (now - prev).abs() > TYPING_UNDO_BURST_SEC,
            _ => true,
        };
        if should_push {
            self.undo_stack.push(self.capture_snapshot());
        }
        self.last_typing_burst_sec = typing_time_sec;
        self.redo_stack.clear();
        self.mutation_counter = self.mutation_counter.wrapping_add(1);
    }

    pub fn record_external_geometry_checkpoint(&mut self) {
        self.push_undo_checkpoint(None);
    }

    pub fn update_geometry_live(&mut self, new_geom: ParagraphGeometry, catalog: &mut FontCatalog) {
        if self.draft_geometry != new_geom {
            self.draft_synthesized_patch = None;
            self.mutation_counter = self.mutation_counter.wrapping_add(1);
        }
        self.draft_geometry = new_geom;
        self.layout_mode = ParagraphLayoutMode::EditedReflow;
        self.rebuild_layout(catalog);
    }

    fn rebuild_layout(&mut self, catalog: &mut FontCatalog) {
        self.cached_plain_text = self.draft_spans.iter().map(|s| s.text.as_str()).collect();
        if self.layout_mode == ParagraphLayoutMode::OriginalPreserved {
            if let Some(quads) = &self.source_original_quads {
                if let Some(orig_layout) = ParagraphLayout::from_original_char_quads(
                    self.draft_geometry.local_bounds,
                    quads,
                ) {
                    if orig_layout.plain_text == self.cached_plain_text {
                        self.layout_generation = self.layout_generation.wrapping_add(1);
                        self.cached_layout = Some(orig_layout);
                        return;
                    }
                }
            }
        }
        let h_scale = if self.engine == BlockEngineKind::ScannedImage {
            self.draft_scan_params.horiz_scale_pct
        } else {
            100.0
        };
        let mut layout = pdf_core::typography::resolve_paragraph_layout_with_horiz_scale(
            catalog,
            &self.draft_spans,
            self.draft_geometry.local_bounds,
            self.draft_line_height,
            self.draft_alignment,
            self.draft_auto_shrink,
            h_scale,
        );
        layout.mode = self.layout_mode;
        self.layout_generation = self.layout_generation.wrapping_add(1);
        self.cached_layout = Some(layout);
    }

    pub fn draft_as_block_content(&self) -> BlockContent {
        if self.cached_plain_text.is_empty() {
            BlockContent::Deleted
        } else {
            BlockContent::Text {
                spans: self.draft_spans.clone(),
                line_height_factor: self.draft_line_height,
                alignment: self.draft_alignment,
                auto_shrink: self.draft_auto_shrink,
            }
        }
    }

    /// Checks whether the active draft has any uncommitted text, formatting, alignment, geometry,
    /// or scan-parameter difference relative to `doc` (fixes B6).
    pub fn has_uncommitted_mutation(&self, doc: &DocumentSession) -> bool {
        if !self.is_active() {
            return false;
        }
        if self.provisional_insert_page.is_some() {
            return !self.cached_plain_text.trim().is_empty() || self.ime.is_composing();
        }
        if self.ime.is_composing() {
            return true;
        }
        let Some(bid) = self.active_block else {
            return false;
        };
        let Some(blk) = doc.block(bid) else {
            return false;
        };
        self.draft_as_block_content() != blk.current
            || self.draft_geometry != blk.geometry
            || self.draft_scan_params != blk.scan_params
            || self.active_draft_synthesized_patch() != blk.active_synthesized_patch()
    }

    fn template_span_at_byte(&self, byte_offset: usize) -> RichSpan {
        if self.draft_spans.is_empty() {
            return RichSpan {
                text: String::new(),
                font_family: "SimSun".to_string(),
                font_size_pt: 11.5,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            };
        }
        let mut cursor = 0usize;
        for sp in &self.draft_spans {
            let end = cursor + sp.text.len();
            if byte_offset <= end {
                let mut t = sp.clone();
                t.text.clear();
                return t;
            }
            cursor = end;
        }
        let mut last = self.draft_spans.last().unwrap().clone();
        last.text.clear();
        last
    }

    /// Replaces byte range `range` across `draft_spans` while preserving all inline rich-text formatting!
    fn splice_rich_text(&mut self, range: Range<usize>, inserted: &str) {
        let style_for_insert = self.template_span_at_byte(range.start);
        let mut new_spans: Vec<RichSpan> = Vec::new();
        let mut cursor = 0usize;
        let mut inserted_done = false;

        for sp in &self.draft_spans {
            let sp_start = cursor;
            let sp_end = cursor + sp.text.len();
            cursor = sp_end;

            if !inserted_done && range.start <= sp_start {
                if !inserted.is_empty() {
                    let mut ins = style_for_insert.clone();
                    ins.text = inserted.to_string();
                    push_or_merge_span(&mut new_spans, ins);
                }
                inserted_done = true;
            }

            if sp_end <= range.start || sp_start >= range.end {
                push_or_merge_span(&mut new_spans, sp.clone());
                continue;
            }

            // Before `range.start`
            if sp_start < range.start {
                let mut pre = sp.clone();
                pre.text = sp.text[..(range.start - sp_start)].to_string();
                push_or_merge_span(&mut new_spans, pre);
            }

            if !inserted_done {
                if !inserted.is_empty() {
                    let mut ins = style_for_insert.clone();
                    ins.text = inserted.to_string();
                    push_or_merge_span(&mut new_spans, ins);
                }
                inserted_done = true;
            }

            // After `range.end`
            if sp_end > range.end {
                let rel_end = range.end.saturating_sub(sp_start);
                let mut post = sp.clone();
                post.text = sp.text[rel_end..].to_string();
                push_or_merge_span(&mut new_spans, post);
            }
        }

        if !inserted_done && !inserted.is_empty() {
            let mut ins = style_for_insert.clone();
            ins.text = inserted.to_string();
            push_or_merge_span(&mut new_spans, ins);
        }

        if new_spans.is_empty() {
            new_spans.push(style_for_insert);
        }
        self.draft_spans = new_spans;
        self.draft_synthesized_patch = None;
    }

    fn apply_span_style_transform<F>(&mut self, mut f: F, catalog: &mut FontCatalog)
    where
        F: FnMut(&mut RichSpan),
    {
        self.push_undo_checkpoint(None);
        self.draft_synthesized_patch = None;
        if let Some(sel) = self.selected_byte_range() {
            // Selection-scoped formatting: split spans at `sel.start` and `sel.end`, mutate strictly inside `sel`!
            let mut out: Vec<RichSpan> = Vec::new();
            let mut cursor = 0usize;
            for sp in &self.draft_spans {
                let s0 = cursor;
                let s1 = cursor + sp.text.len();
                cursor = s1;

                if s1 <= sel.start || s0 >= sel.end {
                    push_or_merge_span(&mut out, sp.clone());
                    continue;
                }
                if s0 < sel.start {
                    let mut pre = sp.clone();
                    pre.text = sp.text[..(sel.start - s0)].to_string();
                    push_or_merge_span(&mut out, pre);
                }
                let mid0 = sel.start.max(s0) - s0;
                let mid1 = sel.end.min(s1) - s0;
                if mid1 > mid0 {
                    let mut mid = sp.clone();
                    mid.text = sp.text[mid0..mid1].to_string();
                    f(&mut mid);
                    push_or_merge_span(&mut out, mid);
                }
                if s1 > sel.end {
                    let mut post = sp.clone();
                    post.text = sp.text[(sel.end - s0)..].to_string();
                    push_or_merge_span(&mut out, post);
                }
            }
            self.draft_spans = out;
        } else {
            for sp in &mut self.draft_spans {
                f(sp);
            }
        }
        self.layout_mode = ParagraphLayoutMode::EditedReflow;
        self.rebuild_layout(catalog);
    }

    pub fn apply_toolbar_action(
        &mut self,
        action: ToolbarAction,
        doc: &mut DocumentSession,
        catalog: &mut FontCatalog,
    ) -> Option<RevisionId> {
        match action {
            ToolbarAction::SetFontFamily(fam) => {
                let sample = self.cached_plain_text.clone();
                let bold = self.primary_span().bold;
                let italic = self.primary_span().italic;
                self.font_match = Some(catalog.match_pdf_font(&fam, bold, italic, &sample));
                self.apply_span_style_transform(|s| s.font_family = fam.clone(), catalog);
                None
            }
            ToolbarAction::StepFontSize(delta) => {
                self.apply_span_style_transform(
                    |s| s.font_size_pt = (s.font_size_pt + delta).clamp(5.0, 96.0),
                    catalog,
                );
                None
            }
            ToolbarAction::ToggleBold => {
                let next_b = !self.primary_span().bold;
                self.apply_span_style_transform(|s| s.bold = next_b, catalog);
                None
            }
            ToolbarAction::ToggleItalic => {
                let next_i = !self.primary_span().italic;
                self.apply_span_style_transform(|s| s.italic = next_i, catalog);
                None
            }
            ToolbarAction::SetColor(c) => {
                self.apply_span_style_transform(|s| s.color = c, catalog);
                None
            }
            ToolbarAction::SetAlignment(align) => {
                if self.draft_alignment != align {
                    self.push_undo_checkpoint(None);
                    self.draft_synthesized_patch = None;
                    self.draft_alignment = align;
                    self.layout_mode = ParagraphLayoutMode::EditedReflow;
                    self.rebuild_layout(catalog);
                }
                None
            }
            ToolbarAction::UpdateScanParams(params) => {
                let prev = self.draft_scan_params;
                if prev != params {
                    self.push_undo_checkpoint(None);
                    let fg_optics_changed = (prev.scan_realism - params.scan_realism).abs() > 1e-4
                        || (prev.stroke_weight_delta - params.stroke_weight_delta).abs() > 1e-4
                        || (prev.horiz_scale_pct - params.horiz_scale_pct).abs() > 1e-3
                        || prev.prefer_same_page_glyphs != params.prefer_same_page_glyphs;
                    if fg_optics_changed {
                        self.draft_synthesized_patch = None;
                    }
                    let h_scale_changed =
                        (prev.horiz_scale_pct - params.horiz_scale_pct).abs() > 1e-3;
                    self.draft_scan_params = params;
                    if h_scale_changed && self.engine == BlockEngineKind::ScannedImage {
                        self.layout_mode = ParagraphLayoutMode::EditedReflow;
                        self.rebuild_layout(catalog);
                    }
                    self.preview_tex = None;
                }
                None
            }
            ToolbarAction::TriggerAiFontSynthesis | ToolbarAction::OpenAiFontSettings => None,
            ToolbarAction::EraseScanBackgroundOnly => {
                if self.provisional_insert_page.is_some() {
                    self.cancel_draft();
                    return None;
                }
                let id = self.active_block?;
                let params = self.draft_scan_params;
                self.cancel_draft();
                doc.delete_block_with_scan_params(id, Some(params))
            }
            ToolbarAction::DeleteBlock => {
                if self.provisional_insert_page.is_some() {
                    self.cancel_draft();
                    return None;
                }
                let id = self.active_block?;
                self.cancel_draft();
                doc.delete_block(id)
            }
            ToolbarAction::CommitBlock => self.commit_to_document(doc),
            ToolbarAction::ExpandFrameToFitOverflow => {
                if let Some(ov) = self.cached_layout.as_ref().and_then(|l| l.overflow) {
                    self.push_undo_checkpoint(None);
                    self.draft_synthesized_patch = None;
                    self.draft_geometry.local_bounds.y1 =
                        self.draft_geometry.local_bounds.y0 + ov.required_height_pt + 4.0;
                    self.layout_mode = ParagraphLayoutMode::EditedReflow;
                    self.rebuild_layout(catalog);
                }
                None
            }
            ToolbarAction::ShrinkFontToFitOverflow => {
                self.push_undo_checkpoint(None);
                self.draft_synthesized_patch = None;
                let h_scale = if self.engine == BlockEngineKind::ScannedImage {
                    self.draft_scan_params.horiz_scale_pct
                } else {
                    100.0
                };
                let (scale, _) = pdf_core::typography::fit_paragraph_font_scale_with_horiz_scale(
                    catalog,
                    &self.draft_spans,
                    self.draft_geometry.local_bounds,
                    self.draft_line_height,
                    self.draft_alignment,
                    0.65,
                    h_scale,
                );
                for sp in &mut self.draft_spans {
                    sp.font_size_pt = (sp.font_size_pt * scale).max(5.0);
                }
                // One-time explicit shrink already updated span font sizes directly (fixes M10!)
                self.draft_auto_shrink = false;
                self.layout_mode = ParagraphLayoutMode::EditedReflow;
                self.rebuild_layout(catalog);
                None
            }
        }
    }

    pub fn primary_span(&self) -> RichSpan {
        self.template_span_at_byte(self.caret_byte)
    }

    pub fn handle_ime_event(&mut self, ev: &egui::ImeEvent, catalog: &mut FontCatalog) {
        if !self.is_active() {
            return;
        }
        match ev {
            egui::ImeEvent::Preedit {
                text,
                active_range_chars,
            } => {
                self.actively_typing = true;
                if !text.is_empty() {
                    self.ime_commit_resolved_pending = false;
                }
                self.ime.preedit = text.clone();
                self.ime.active_range_chars = active_range_chars.clone();
                self.phase = if text.is_empty() {
                    EditorSessionPhase::Editing
                } else {
                    EditorSessionPhase::Composing
                };
            }
            egui::ImeEvent::Commit(committed) => {
                self.actively_typing = true;
                self.ime.clear();
                self.phase = EditorSessionPhase::Editing;
                if !committed.is_empty() {
                    self.push_undo_checkpoint(None);
                    let target = self
                        .selected_byte_range()
                        .unwrap_or(self.caret_byte..self.caret_byte);
                    let start = target.start;
                    self.splice_rich_text(target, committed);
                    self.layout_mode = ParagraphLayoutMode::EditedReflow;
                    self.rebuild_layout(catalog);
                    self.caret_byte = (start + committed.len()).min(self.cached_plain_text.len());
                    self.caret_affinity = CaretAffinity::Trailing;
                    self.selection_anchor_byte = None;
                }
                if self.pending_ime_transition.is_some() {
                    self.ime_commit_resolved_pending = true;
                }
            }
            egui::ImeEvent::DeleteSurrounding {
                before_chars,
                after_chars,
            } => {
                let mut safe_caret = self.caret_byte.min(self.cached_plain_text.len());
                while safe_caret > 0 && !self.cached_plain_text.is_char_boundary(safe_caret) {
                    safe_caret -= 1;
                }
                self.caret_byte = safe_caret;
                let pre = &self.cached_plain_text[..self.caret_byte];
                let post = &self.cached_plain_text[self.caret_byte..];
                let del_start = pre
                    .char_indices()
                    .rev()
                    .nth(before_chars.saturating_sub(1))
                    .map(|(i, _)| if *before_chars == 0 { self.caret_byte } else { i })
                    .unwrap_or(0);
                let del_end = if *after_chars == 0 {
                    self.caret_byte
                } else {
                    post.char_indices()
                        .nth(*after_chars)
                        .map(|(i, _)| self.caret_byte + i)
                        .unwrap_or(self.cached_plain_text.len())
                };
                if del_start < del_end {
                    self.push_undo_checkpoint(None);
                    self.splice_rich_text(del_start..del_end, "");
                    self.layout_mode = ParagraphLayoutMode::EditedReflow;
                    self.rebuild_layout(catalog);
                    self.caret_byte = del_start.min(self.cached_plain_text.len());
                    self.selection_anchor_byte = None;
                }
            }
            _ => {
                self.ime.clear();
                if self.phase == EditorSessionPhase::Composing {
                    self.phase = EditorSessionPhase::Editing;
                }
            }
        }
    }

    pub fn handle_text_insert(&mut self, text: &str, now_sec: f64, catalog: &mut FontCatalog) {
        if !self.is_active() || text.is_empty() || self.ime.is_composing() {
            return;
        }
        // Filter control chars other than explicit tab/space
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        self.actively_typing = true;
        self.push_undo_checkpoint(Some(now_sec));
        let target = self
            .selected_byte_range()
            .unwrap_or(self.caret_byte..self.caret_byte);
        let start = target.start;
        self.splice_rich_text(target, &clean);
        self.layout_mode = ParagraphLayoutMode::EditedReflow;
        self.rebuild_layout(catalog);
        self.caret_byte = (start + clean.len()).min(self.cached_plain_text.len());
        self.caret_affinity = CaretAffinity::Trailing;
        self.selection_anchor_byte = None;
    }

    /// Handles clipboard paste while preserving normalized multiline `\n` breaks (fixes N2).
    pub fn handle_paste_text(&mut self, pasted: &str, catalog: &mut FontCatalog) {
        if !self.is_active() || pasted.is_empty() || self.ime.is_composing() {
            return;
        }
        let normalized = pasted.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
        let clean: String = normalized
            .chars()
            .filter(|&c| c == '\n' || !c.is_control())
            .collect();
        if clean.is_empty() {
            return;
        }
        self.actively_typing = true;
        self.push_undo_checkpoint(None);
        let target = self
            .selected_byte_range()
            .unwrap_or(self.caret_byte..self.caret_byte);
        let start = target.start;
        self.splice_rich_text(target, &clean);
        self.layout_mode = ParagraphLayoutMode::EditedReflow;
        self.rebuild_layout(catalog);
        self.caret_byte = (start + clean.len()).min(self.cached_plain_text.len());
        self.caret_affinity = CaretAffinity::Trailing;
        self.selection_anchor_byte = None;
    }

    pub fn undo_draft(&mut self, catalog: &mut FontCatalog) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push(self.capture_snapshot());
        self.last_typing_burst_sec = None;
        self.restore_snapshot(prev, catalog);
        true
    }

    pub fn redo_draft(&mut self, catalog: &mut FontCatalog) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(self.capture_snapshot());
        self.last_typing_burst_sec = None;
        self.restore_snapshot(next, catalog);
        true
    }

    pub fn handle_key_press(
        &mut self,
        key: egui::Key,
        modifiers: egui::Modifiers,
        doc: &mut DocumentSession,
        catalog: &mut FontCatalog,
    ) -> Option<RevisionId> {
        if !self.is_active() {
            return None;
        }

        match classify_key_during_editing(&self.ime, key, modifiers) {
            KeyFilterDecision::ConsumedByIme => return None,
            KeyFilterDecision::CancelImePreeditOnly => {
                self.ime.clear();
                self.ime.interrupt_next_frame = true;
                self.pending_ime_transition = None;
                self.ime_commit_resolved_pending = false;
                self.phase = EditorSessionPhase::Editing;
                return None;
            }
            KeyFilterDecision::ForwardToEditor => {}
        }

        let cmd = modifiers.command || modifiers.ctrl;

        if cmd && key == egui::Key::Enter {
            // R2-M5: Record pending commit continuation until OS IME resolves composition!
            if self.ime.is_composing() {
                self.pending_ime_transition = Some(PendingImeTransition::CommitDraft);
                return None;
            }
            return self.commit_to_document(doc);
        }

        if key == egui::Key::Escape {
            if self.selected_byte_range().is_some() {
                self.selection_anchor_byte = None;
            } else {
                self.cancel_draft();
            }
            return None;
        }

        if cmd && modifiers.shift && key == egui::Key::Z {
            self.redo_draft(catalog);
            return None;
        }
        if cmd && key == egui::Key::Y {
            self.redo_draft(catalog);
            return None;
        }
        if cmd && key == egui::Key::Z {
            self.undo_draft(catalog);
            return None;
        }
        if cmd && key == egui::Key::A {
            self.selection_anchor_byte = Some(0);
            self.caret_byte = self.cached_plain_text.len();
            return None;
        }

        match key {
            egui::Key::ArrowLeft => {
                if !modifiers.shift {
                    if let Some(sel) = self.selected_byte_range() {
                        self.caret_byte = sel.start;
                        self.caret_affinity = CaretAffinity::Trailing;
                        self.selection_anchor_byte = None;
                        return None;
                    }
                } else if self.selection_anchor_byte.is_none() {
                    self.selection_anchor_byte = Some(self.caret_byte);
                }
                self.caret_byte =
                    CaretNavigator::prev_grapheme_offset(&self.cached_plain_text, self.caret_byte);
                self.caret_affinity = CaretAffinity::Trailing;
                if !modifiers.shift {
                    self.selection_anchor_byte = None;
                }
            }
            egui::Key::ArrowRight => {
                if !modifiers.shift {
                    if let Some(sel) = self.selected_byte_range() {
                        self.caret_byte = sel.end;
                        self.caret_affinity = CaretAffinity::Trailing;
                        self.selection_anchor_byte = None;
                        return None;
                    }
                } else if self.selection_anchor_byte.is_none() {
                    self.selection_anchor_byte = Some(self.caret_byte);
                }
                self.caret_byte =
                    CaretNavigator::next_grapheme_offset(&self.cached_plain_text, self.caret_byte);
                self.caret_affinity = CaretAffinity::Trailing;
                if !modifiers.shift {
                    self.selection_anchor_byte = None;
                }
            }
            egui::Key::ArrowUp | egui::Key::ArrowDown => {
                if let Some(layout) = &self.cached_layout {
                    let cur =
                        CaretNavigator::caret_for_byte_with_affinity(layout, self.caret_byte, self.caret_affinity);
                    let target_line = if key == egui::Key::ArrowUp {
                        cur.line_index.saturating_sub(1)
                    } else {
                        (cur.line_index + 1).min(layout.lines.len().saturating_sub(1))
                    };
                    if modifiers.shift && self.selection_anchor_byte.is_none() {
                        self.selection_anchor_byte = Some(self.caret_byte);
                    }
                    let mid_y = 0.5
                        * (layout.lines[target_line].top_y_pt
                            + layout.lines[target_line].bottom_y_pt);
                    let (hit_byte, hit_aff) =
                        CaretNavigator::hit_test_local_with_affinity(layout, cur.x_pt, mid_y);
                    self.caret_byte = hit_byte;
                    self.caret_affinity = hit_aff;
                    if !modifiers.shift {
                        self.selection_anchor_byte = None;
                    }
                }
            }
            egui::Key::Home => {
                if modifiers.shift && self.selection_anchor_byte.is_none() {
                    self.selection_anchor_byte = Some(self.caret_byte);
                }
                if let Some(layout) = &self.cached_layout {
                    let cur =
                        CaretNavigator::caret_for_byte_with_affinity(layout, self.caret_byte, self.caret_affinity);
                    self.caret_byte = layout.lines[cur.line_index].byte_range.start;
                    self.caret_affinity = CaretAffinity::Trailing;
                } else {
                    self.caret_byte = 0;
                    self.caret_affinity = CaretAffinity::Trailing;
                }
                if !modifiers.shift {
                    self.selection_anchor_byte = None;
                }
            }
            egui::Key::End => {
                if modifiers.shift && self.selection_anchor_byte.is_none() {
                    self.selection_anchor_byte = Some(self.caret_byte);
                }
                if let Some(layout) = &self.cached_layout {
                    let cur =
                        CaretNavigator::caret_for_byte_with_affinity(layout, self.caret_byte, self.caret_affinity);
                    self.caret_byte = layout.lines[cur.line_index].byte_range.end;
                    // R2-U2: Keep caret visually anchored to the end of this wrapped line rather than jumping to line + 1!
                    self.caret_affinity = if cur.line_index + 1 < layout.lines.len() {
                        CaretAffinity::Leading
                    } else {
                        CaretAffinity::Trailing
                    };
                } else {
                    self.caret_byte = self.cached_plain_text.len();
                    self.caret_affinity = CaretAffinity::Trailing;
                }
                if !modifiers.shift {
                    self.selection_anchor_byte = None;
                }
            }
            egui::Key::Backspace => {
                self.actively_typing = true;
                let range = if let Some(sel) = self.selected_byte_range() {
                    Some(sel)
                } else if self.caret_byte > 0 {
                    let prev = CaretNavigator::prev_grapheme_offset(
                        &self.cached_plain_text,
                        self.caret_byte,
                    );
                    Some(prev..self.caret_byte)
                } else {
                    None
                };
                if let Some(r) = range {
                    self.push_undo_checkpoint(None);
                    let next_caret = r.start;
                    self.splice_rich_text(r, "");
                    self.layout_mode = ParagraphLayoutMode::EditedReflow;
                    self.rebuild_layout(catalog);
                    self.caret_byte = next_caret.min(self.cached_plain_text.len());
                    self.selection_anchor_byte = None;
                }
            }
            egui::Key::Delete => {
                self.actively_typing = true;
                let range = if let Some(sel) = self.selected_byte_range() {
                    Some(sel)
                } else if self.caret_byte < self.cached_plain_text.len() {
                    let next = CaretNavigator::next_grapheme_offset(
                        &self.cached_plain_text,
                        self.caret_byte,
                    );
                    Some(self.caret_byte..next)
                } else {
                    None
                };
                if let Some(r) = range {
                    self.push_undo_checkpoint(None);
                    let next_caret = r.start;
                    self.splice_rich_text(r, "");
                    self.layout_mode = ParagraphLayoutMode::EditedReflow;
                    self.rebuild_layout(catalog);
                    self.caret_byte = next_caret.min(self.cached_plain_text.len());
                    self.selection_anchor_byte = None;
                }
            }
            egui::Key::Enter => {
                self.actively_typing = true;
                self.push_undo_checkpoint(None);
                let target = self
                    .selected_byte_range()
                    .unwrap_or(self.caret_byte..self.caret_byte);
                let start = target.start;
                self.splice_rich_text(target, "\n");
                self.layout_mode = ParagraphLayoutMode::EditedReflow;
                self.rebuild_layout(catalog);
                self.caret_byte = (start + 1).min(self.cached_plain_text.len());
                self.selection_anchor_byte = None;
            }
            _ => {}
        }

        None
    }

    pub fn place_caret_from_page_point(&mut self, pt: PagePoint, extend_selection: bool) {
        let Some(layout) = &self.cached_layout else {
            return;
        };
        let (lx, ly) = self
            .draft_geometry
            .local_to_page
            .inverse()
            .map(|inv| inv.apply(pt.x, pt.y))
            .unwrap_or((pt.x, pt.y));
        let (hit, aff) = CaretNavigator::hit_test_local_with_affinity(layout, lx, ly);
        if extend_selection {
            if self.selection_anchor_byte.is_none() {
                self.selection_anchor_byte = Some(self.caret_byte);
            }
        } else {
            self.selection_anchor_byte = Some(hit);
        }
        self.caret_byte = hit;
        self.caret_affinity = aff;
    }

    pub fn select_word_at_caret(&mut self) {
        let mut cursor = 0usize;
        for word in self.cached_plain_text.split_word_bounds() {
            let start = cursor;
            let end = cursor + word.len();
            if self.caret_byte >= start && self.caret_byte <= end && !word.trim().is_empty() {
                self.selection_anchor_byte = Some(start);
                self.caret_byte = end;
                return;
            }
            cursor = end;
        }
    }

    pub fn select_all_paragraph(&mut self) {
        self.selection_anchor_byte = Some(0);
        self.caret_byte = self.cached_plain_text.len();
    }

    pub fn on_pointer_moved(&mut self) {
        self.actively_typing = false;
    }

    pub fn on_window_focus_lost(&mut self) {
        // Alt-Tab / window blur MUST preserve active draft without surprise auto-commit!
    }

    pub fn cancel_draft(&mut self) {
        self.phase = EditorSessionPhase::Idle;
        self.active_block = None;
        self.provisional_insert_page = None;
        self.clean_surface_ready = false;
        self.actively_typing = false;
        self.ime.clear();
        self.pending_ime_transition = None;
        self.source_original_quads = None;
        self.draft_synthesized_patch = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.preview_tex = None;
    }

    pub fn commit_to_document(&mut self, doc: &mut DocumentSession) -> Option<RevisionId> {
        if !self.is_active() {
            return None;
        }
        // R2-M5: Record pending commit continuation without clearing or interrupting active IME composition!
        if self.ime.is_composing() {
            self.pending_ime_transition = Some(PendingImeTransition::CommitDraft);
            return None;
        }

        if let Some(ins_page) = self.provisional_insert_page {
            if self.cached_plain_text.trim().is_empty() {
                self.cancel_draft();
                return None;
            }
            let content = self.draft_as_block_content();
            let geom = self.draft_geometry;
            self.cancel_draft();
            let (_, rev) = doc.insert_new_block(ins_page, BlockEngineKind::NativeVector, content, geom);
            return Some(rev);
        }

        let id = self.active_block?;
        // M6: Verify target block exists before dismissing active draft!
        doc.block(id)?;

        // M3 & M7: Commit content, geometry, scan_params, and intended `SynthesizedScanPatch`
        // in ONE atomic revision so Ctrl+Z never requires two steps!
        let new_content = self.draft_as_block_content();
        let geom = self.draft_geometry;
        let scan = Some(self.draft_scan_params);
        let synth = self.active_draft_synthesized_patch().cloned();
        self.cancel_draft();
        doc.commit_block_edit_with_patch(id, new_content, geom, scan, Some(synth))
    }

    pub fn click_empty_canvas(&mut self, doc: &mut DocumentSession) -> Option<RevisionId> {
        self.commit_to_document(doc)
    }

    pub fn current_caret_stop(&self) -> CaretStop {
        match &self.cached_layout {
            Some(l) => {
                CaretNavigator::caret_for_byte_with_affinity(l, self.caret_byte, self.caret_affinity)
            }
            None => CaretStop {
                byte_index: 0,
                line_index: 0,
                x_pt: 0.0,
                top_y_pt: 0.0,
                bottom_y_pt: 14.0,
            },
        }
    }

    /// Paints Layer 3 (selection highlight, live `ParagraphLayout` glyphs via `SwashCache`,
    /// inline underlined IME preedit, blinking caret, and frame border) and emits `egui::IMEOutput`.
    pub fn paint_layer3_and_emit_ime(
        &mut self,
        ui: &mut egui::Ui,
        xform: &PageViewportTransform,
        catalog: &mut FontCatalog,
        tokens: ThemeTokens,
        layer2_surface_painted: bool,
        page_glyph_atlas: Option<&pdf_core::scan::PageGlyphAtlas>,
    ) -> egui::Rect {
        let page_rect = self.draft_geometry.page_bounds();
        let frame_screen = ViewportState::page_rect_to_screen(xform, page_rect);
        let accent = if self.engine == BlockEngineKind::ScannedImage {
            tokens.scan_accent
        } else {
            tokens.vector_accent
        };

        let painter = ui.painter();

        // 1. Paint subtle editing frame border
        painter.rect_stroke(
            frame_screen.expand(2.0),
            egui::CornerRadius::same(4),
            egui::Stroke::new(1.5, accent),
            egui::StrokeKind::Outside,
        );

        let local_origin = self.draft_geometry.local_bounds;
        let local_to_screen_rect = |lx0: f64, ly0: f64, lx1: f64, ly1: f64| -> egui::Rect {
            let (p0x, p0y) = self
                .draft_geometry
                .local_to_page
                .apply(local_origin.x0 + lx0, local_origin.y0 + ly0);
            let (p1x, p1y) = self
                .draft_geometry
                .local_to_page
                .apply(local_origin.x0 + lx1, local_origin.y0 + ly1);
            ViewportState::page_rect_to_screen(xform, RectPt::new(p0x, p0y, p1x, p1y))
        };

        // 2. B7 + M1 + R2-U5: Paint localized provisional paper backdrop BEFORE selection highlights,
        // covering separate original/destination bounds (never their union rectangle across intervening content!)
        let use_provisional_backdrop =
            self.should_paint_provisional_backdrop_and_glyphs(layer2_surface_painted);
        if use_provisional_backdrop {
            let paper_fill = if self.engine == BlockEngineKind::ScannedImage {
                egui::Color32::from_rgba_unmultiplied(249, 247, 242, 246)
            } else {
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 246)
            };
            let orig_scr = ViewportState::page_rect_to_screen(xform, self.original_page_bounds);
            painter.rect_filled(orig_scr.expand(1.5), egui::CornerRadius::same(2), paper_fill);
            if self.original_page_bounds != page_rect {
                painter.rect_filled(
                    frame_screen.expand(1.5),
                    egui::CornerRadius::same(2),
                    paper_fill,
                );
            }
        }

        // 3. Paint selection highlight rectangles across wrapped lines (always visible above provisional backdrop!)
        if let (Some(sel), Some(layout)) = (self.selected_byte_range(), &self.cached_layout) {
            let sel_fill = if tokens.is_dark {
                egui::Color32::from_rgba_unmultiplied(0x3B, 0x82, 0xF6, 95)
            } else {
                egui::Color32::from_rgba_unmultiplied(0x25, 0x63, 0xEB, 70)
            };
            for cl in &layout.clusters {
                if cl.byte_range.end > sel.start && cl.byte_range.start < sel.end {
                    let r = local_to_screen_rect(cl.x0_pt, cl.top_y_pt, cl.x1_pt, cl.bottom_y_pt);
                    painter.rect_filled(r, egui::CornerRadius::same(2), sel_fill);
                }
            }
        }

        let has_active_ai_patch = self.active_draft_synthesized_patch().is_some();
        let can_paint_glyphs = ((self.should_paint_replacement_glyphs() || has_active_ai_patch)
            && (layer2_surface_painted || self.provisional_insert_page.is_some()))
            || use_provisional_backdrop;
        if can_paint_glyphs {
            if let Some(ai_patch) = self.active_draft_synthesized_patch().cloned() {
                let mut hasher = DefaultHasher::new();
                0xA1F0_7759u64.hash(&mut hasher);
                ai_patch.for_plain_text.hash(&mut hasher);
                ai_patch.width.hash(&mut hasher);
                ai_patch.height.hash(&mut hasher);
                ai_patch.provider_label.hash(&mut hasher);
                let key_hash = hasher.finish();
                let needs_upload = self
                    .preview_tex
                    .as_ref()
                    .map(|(h, _, _)| *h != key_hash)
                    .unwrap_or(true);
                if needs_upload {
                    if let Some(feathered) =
                        pdf_core::scan::feather_synthesized_patch_rgba(&ai_patch)
                    {
                        let size = [feathered.width() as usize, feathered.height() as usize];
                        let color_img =
                            egui::ColorImage::from_rgba_unmultiplied(size, feathered.as_raw());
                        let handle = ui.ctx().load_texture(
                            "paragraph_ai_synth_patch",
                            color_img,
                            egui::TextureOptions::LINEAR,
                        );
                        self.preview_tex = Some((key_hash, 1.0, handle));
                    }
                }
                if let Some((_, _, tex)) = &self.preview_tex {
                    painter.image(
                        tex.id(),
                        frame_screen,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                }
            } else if let Some(layout) = &self.cached_layout {
                let ppp = ui.ctx().pixels_per_point() as f64;
                let reported_max = ui.input(|i| i.max_texture_side as u32);
                let max_tex_side = if reported_max == 0 {
                    2048
                } else {
                    reported_max.min(pdf_core::scan::MAX_PARAGRAPH_TEXTURE_SIDE)
                };
                let raw_dpi = (72.0 * xform.zoom * ppp).clamp(72.0, 360.0);
                let eff_dpi = clamp_paragraph_raster_dpi(layout, raw_dpi, max_tex_side);
                let mut render_params = self.draft_scan_params;
                if self.engine != BlockEngineKind::ScannedImage {
                    render_params.scan_realism = 0.0;
                    render_params.stroke_weight_delta = 0.0;
                    render_params.horiz_scale_pct = 100.0;
                    render_params.prefer_same_page_glyphs = false;
                } else if let Some(bid) = self.active_block {
                    // M4: Match export's exact `blk.scan_params.grain_seed ^ blk.id.0`!
                    render_params.grain_seed ^= bid.0;
                }

                let mut hasher = DefaultHasher::new();
                self.layout_generation.hash(&mut hasher);
                ((eff_dpi * 4.0).round() as u32).hash(&mut hasher);
                max_tex_side.hash(&mut hasher);
                ((render_params.scan_realism * 100.0).round() as i32).hash(&mut hasher);
                ((render_params.stroke_weight_delta * 100.0).round() as i32).hash(&mut hasher);
                ((render_params.horiz_scale_pct * 10.0).round() as i32).hash(&mut hasher);
                render_params.prefer_same_page_glyphs.hash(&mut hasher);
                let active_atlas_gen = if render_params.prefer_same_page_glyphs {
                    page_glyph_atlas.map(|a| a.generation).unwrap_or(0)
                } else {
                    0
                };
                active_atlas_gen.hash(&mut hasher);
                render_params.grain_seed.hash(&mut hasher);
                let key_hash = hasher.finish();

                let needs_regen = self
                    .preview_tex
                    .as_ref()
                    .map(|(h, _, _)| *h != key_hash)
                    .unwrap_or(true);
                if needs_regen {
                    let raster = rasterize_layout_with_optics(
                        catalog,
                        layout,
                        eff_dpi,
                        &render_params,
                        max_tex_side,
                        page_glyph_atlas,
                    );
                    let size = [raster.image.width() as usize, raster.image.height() as usize];
                    let color_img =
                        egui::ColorImage::from_rgba_unmultiplied(size, raster.image.as_raw());
                    let handle = ui.ctx().load_texture(
                        "paragraph_live_glyphs",
                        color_img,
                        egui::TextureOptions::LINEAR,
                    );
                    self.preview_tex = Some((key_hash, raster.pixels_per_point.max(1e-6), handle));
                }

                if let Some((_, scale, tex)) = &self.preview_tex {
                    let res = tex.resolution();
                    let w_pt = res[0] as f64 / *scale;
                    let h_pt = res[1] as f64 / *scale;
                    let dst = local_to_screen_rect(0.0, 0.0, w_pt, h_pt);
                    painter.image(
                        tex.id(),
                        dst,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                }
            }
        }

        // 4. Compute exact caret screen rect & inline IME preedit overlay
        let caret = self.current_caret_stop();
        let mut caret_screen = local_to_screen_rect(
            caret.x_pt,
            caret.top_y_pt,
            caret.x_pt + 1.5,
            caret.bottom_y_pt,
        );
        if caret_screen.width() < 2.0 {
            caret_screen.max.x = caret_screen.min.x + 2.0;
        }

        if self.ime.is_composing() {
            let font_px =
                (self.primary_span().font_size_pt * xform.zoom) as f32;
            let galley = painter.layout_no_wrap(
                self.ime.preedit.clone(),
                egui::FontId::new(font_px.max(11.0), egui::FontFamily::Proportional),
                tokens.text_primary,
            );
            let pre_rect =
                egui::Rect::from_min_size(caret_screen.min, galley.size() + egui::vec2(6.0, 2.0));
            painter.rect_filled(
                pre_rect,
                egui::CornerRadius::same(3),
                tokens.surface_elevated,
            );
            painter.galley(
                caret_screen.min + egui::vec2(3.0, 1.0),
                galley,
                tokens.text_primary,
            );
            painter.line_segment(
                [
                    egui::pos2(pre_rect.min.x + 2.0, pre_rect.max.y - 1.0),
                    egui::pos2(pre_rect.max.x - 2.0, pre_rect.max.y - 1.0),
                ],
                egui::Stroke::new(1.8, accent),
            );
            caret_screen = egui::Rect::from_min_size(
                egui::pos2(pre_rect.max.x, pre_rect.min.y),
                egui::vec2(2.0, pre_rect.height()),
            );
        } else {
            painter.rect_filled(caret_screen, egui::CornerRadius::ZERO, accent);
        }

        // 5. Emit accurate `egui::IMEOutput` for OS Chinese IME candidate window positioning
        let interrupt = std::mem::replace(&mut self.ime.interrupt_next_frame, false);
        let ime_out = build_egui_ime_output(frame_screen, caret_screen, interrupt);
        ui.ctx().output_mut(|o| {
            o.ime = Some(ime_out);
        });

        frame_screen
    }
}

fn push_or_merge_span(out: &mut Vec<RichSpan>, span: RichSpan) {
    if let Some(last) = out.last_mut() {
        if last.font_family == span.font_family
            && (last.font_size_pt - span.font_size_pt).abs() < 1e-4
            && last.color == span.color
            && last.bold == span.bold
            && last.italic == span.italic
        {
            last.text.push_str(&span.text);
            return;
        }
    }
    out.push(span);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::floating_toolbar::{
        compute_adaptive_handles, FloatingToolbarAnchor, ResizeHandleKind,
    };
    use crate::scheduler::{is_job_result_fresh, ActiveViewIdentity, JobKey, JobKind};
    use pdf_core::document::{
        BlockContent, BlockEngineKind, ColorRgba, DocumentId, EditCapability, EditableBlock,
        RichSpan, ScanRepairParams, SourceAnchor, TextAlignment,
    };
    use pdf_core::geometry::{ParagraphGeometry, RectPt};

    fn make_session_with_one_block() -> (DocumentSession, BlockId) {
        let rect = RectPt::new(60.0, 120.0, 360.0, 160.0);
        let geom = ParagraphGeometry::from_page_rect(rect);
        let content = BlockContent::Text {
            spans: vec![RichSpan {
                text: "初始合同条款".to_string(),
                font_family: "SimSun".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.35,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let blk = EditableBlock {
            id: BlockId(1),
            engine: BlockEngineKind::NativeVector,
            capability: EditCapability::NativeEditable,
            source: SourceAnchor::NativeGlyphs {
                page_index: 0,
                glyph_ids: vec![1, 2, 3],
                original_bounds: rect,
                source_font_postscript: "SimSun".to_string(),
                original_char_quads: Vec::new(),
            },
            original_content: content.clone(),
            original_geometry: geom,
            current: content,
            geometry: geom,
            scan_params: ScanRepairParams::default(),
            synthesized_patch: None,
            z_order: 1,
            dirty: false,
            version: 0,
        };
        (
            DocumentSession::new(DocumentId(1), b"%PDF-1.7".to_vec(), vec![blk]),
            BlockId(1),
        )
    }

    #[test]
    fn test_ime_composition_isolation_and_frame0_buffering() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let (mut doc, bid) = make_session_with_one_block();
        let mut editor = ParagraphEditingSession::default();

        // Frame 0: user clicks block BEFORE Layer 2 clean surface finishes!
        editor.begin_editing(&doc, bid, &mut catalog);
        assert!(!editor.clean_surface_ready);
        // Must NOT paint double replacement glyphs over still-visible original glyphs
        assert!(!editor.should_paint_replacement_glyphs());

        // User immediately starts Chinese Pinyin IME preedit on Frame 0
        editor.handle_ime_event(
            &egui::ImeEvent::Preedit {
                text: "zhongguo".to_string(),
                active_range_chars: Some(0..8),
            },
            &mut catalog,
        );
        assert_eq!(editor.phase, EditorSessionPhase::Composing);

        // Pressing Space, Enter, '1' while composing must NOT insert raw chars or commit
        let before_txt = editor.draft_plain_text().to_string();
        assert_eq!(
            editor.handle_key_press(
                egui::Key::Enter,
                egui::Modifiers::NONE,
                &mut doc,
                &mut catalog
            ),
            None
        );
        assert_eq!(
            editor.handle_key_press(
                egui::Key::Space,
                egui::Modifiers::NONE,
                &mut doc,
                &mut catalog
            ),
            None
        );
        assert_eq!(
            editor.handle_key_press(
                egui::Key::Num1,
                egui::Modifiers::NONE,
                &mut doc,
                &mut catalog
            ),
            None
        );
        assert_eq!(editor.draft_plain_text(), before_txt);

        // Pressing Esc during composition cancels ONLY preedit, keeping paragraph editing session alive!
        editor.handle_key_press(
            egui::Key::Escape,
            egui::Modifiers::NONE,
            &mut doc,
            &mut catalog,
        );
        assert_eq!(editor.phase, EditorSessionPhase::Editing);
        assert_eq!(editor.active_block, Some(bid));

        // Now user composes and commits "中国" before Layer 2 arrives
        editor.handle_ime_event(
            &egui::ImeEvent::Preedit {
                text: "zhongguo".to_string(),
                active_range_chars: Some(0..8),
            },
            &mut catalog,
        );
        editor.handle_ime_event(&egui::ImeEvent::Commit("中国".to_string()), &mut catalog);
        assert!(editor.draft_plain_text().contains("中国"));
        // Still waiting for Layer 2 -> no double-glyph ghosting
        assert!(!editor.should_paint_replacement_glyphs());

        // Layer 2 clean surface arrives -> atomic swap enables live glyphs immediately with buffered "中国"!
        editor.notify_clean_surface_ready(bid);
        assert!(editor.should_paint_replacement_glyphs());
        assert!(editor.draft_plain_text().contains("中国"));
    }

    #[test]
    fn test_floating_toolbar_hysteresis_never_jumps_during_typing() {
        let viewport = egui::Rect::from_min_max(egui::pos2(0.0, 48.0), egui::pos2(1280.0, 800.0));
        let initial_frame =
            egui::Rect::from_min_max(egui::pos2(200.0, 180.0), egui::pos2(600.0, 220.0));
        let tb_size = egui::vec2(340.0, 38.0);

        let mut anchor = FloatingToolbarAnchor::compute_initial(initial_frame, viewport, tb_size);
        let initial_rect = anchor.rect;
        assert!(initial_rect.max.y <= initial_frame.min.y - 8.0);

        // Paragraph grows taller downward by 90pt across 4 lines of typing + small 10pt top nudge (< 28pt hysteresis)
        let grown_frame =
            egui::Rect::from_min_max(egui::pos2(200.0, 174.0), egui::pos2(600.0, 310.0));
        anchor.update_for_frame(grown_frame, viewport, true);
        assert_eq!(
            anchor.rect, initial_rect,
            "Toolbar jumped while user was typing!"
        );
    }

    #[test]
    fn test_noop_click_away_creates_no_revision_and_alt_tab_preserves_draft() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let (mut doc, bid) = make_session_with_one_block();
        let mut editor = ParagraphEditingSession::default();

        // 1. Click into block, move cursor, click away without mutating -> zero history entry!
        editor.begin_editing(&doc, bid, &mut catalog);
        assert_eq!(editor.layout_mode, ParagraphLayoutMode::OriginalPreserved);
        editor.handle_key_press(
            egui::Key::ArrowRight,
            egui::Modifiers::NONE,
            &mut doc,
            &mut catalog,
        );
        let rev = editor.click_empty_canvas(&mut doc);
        assert_eq!(rev, None);
        assert_eq!(doc.current_revision(), RevisionId(0));

        // 2. Type two bursts separated by > 0.7s, verify intra-draft Undo, verify Alt-Tab preserves draft
        editor.begin_editing(&doc, bid, &mut catalog);
        editor.handle_text_insert("【第一段新增】", 1.0, &mut catalog);
        assert_eq!(editor.layout_mode, ParagraphLayoutMode::EditedReflow);
        editor.handle_text_insert("【第二段新增】", 2.5, &mut catalog);
        assert!(editor.draft_plain_text().contains("【第二段新增】"));

        // Alt-Tab focus loss preserves uncommitted draft
        editor.on_window_focus_lost();
        assert_eq!(editor.active_block, Some(bid));
        assert_eq!(doc.current_revision(), RevisionId(0));

        // Intra-draft Ctrl+Z undoes only the second burst, keeping the first burst!
        let ctrl = egui::Modifiers {
            command: true,
            ctrl: true,
            ..Default::default()
        };
        editor.handle_key_press(egui::Key::Z, ctrl, &mut doc, &mut catalog);
        assert!(editor.draft_plain_text().contains("【第一段新增】"));
        assert!(!editor.draft_plain_text().contains("【第二段新增】"));

        // Click empty canvas -> commits ONE atomic document revision!
        let committed = editor.click_empty_canvas(&mut doc);
        assert_eq!(committed, Some(RevisionId(1)));
        assert!(doc
            .block(bid)
            .unwrap()
            .current
            .plain_text()
            .contains("【第一段新增】"));
    }

    #[test]
    fn test_scheduler_drops_stale_revision_and_doc_results() {
        let active = ActiveViewIdentity {
            doc_id: DocumentId(2),
            revision: RevisionId(5),
            min_generation: 10,
        };
        let fresh = JobKey {
            doc_id: DocumentId(2),
            revision: RevisionId(5),
            page_index: 0,
            generation: 10,
            kind: JobKind::PageOcr,
        };
        let stale_rev = JobKey {
            revision: RevisionId(4),
            ..fresh
        };
        let stale_doc = JobKey {
            doc_id: DocumentId(1),
            ..fresh
        };
        let stale_gen = JobKey {
            generation: 9,
            ..fresh
        };

        assert!(is_job_result_fresh(&fresh, &active));
        assert!(!is_job_result_fresh(&stale_rev, &active));
        assert!(!is_job_result_fresh(&stale_doc, &active));
        assert!(!is_job_result_fresh(&stale_gen, &active));
    }

    #[test]
    fn test_small_frame_collapses_handles_and_hides_while_typing() {
        let small = egui::Rect::from_min_max(egui::pos2(100.0, 100.0), egui::pos2(165.0, 118.0));
        // Hidden while actively typing
        assert!(compute_adaptive_handles(small, true).is_empty());

        // Visible on pointer motion, collapsed to 4 corners + 1 external move grip (no overlapping mid-edge handles)
        let handles = compute_adaptive_handles(small, false);
        assert_eq!(handles.len(), 5);
        assert!(handles.iter().any(|h| h.kind == ResizeHandleKind::MoveGrip));
        assert!(!handles.iter().any(|h| h.kind == ResizeHandleKind::North));
        for h in &handles {
            assert!(h.hit_rect.width() >= 14.0 && h.hit_rect.height() >= 14.0);
        }
    }
}
