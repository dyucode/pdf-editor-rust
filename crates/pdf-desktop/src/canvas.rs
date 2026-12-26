use eframe::egui;
use pdf_core::document::{
    BlockEngineKind, BlockId, DocumentSession, EditCapability, ScanRepairParams,
};
use pdf_core::geometry::{PageBoxSpec, PagePoint, ParagraphGeometry, RectPt};
use pdf_core::typography::FontCatalog;

use crate::commands::ActiveTool;
use crate::floating_toolbar::{
    compute_adaptive_handles, render_floating_toolbar, render_overflow_action_bar,
    FloatingToolbarAnchor, ResizeHandleKind, ToolbarRenderProps,
};
use crate::paragraph_editor::{
    EditorSessionPhase, ParagraphEditingSession, PendingImeTransition,
};
use crate::theme::ThemeTokens;
use crate::viewport::ViewportState;

#[derive(Debug, Clone, Copy)]
pub struct ActiveResizeDrag {
    pub handle: ResizeHandleKind,
    pub start_pointer_page: PagePoint,
    pub start_rect_page: RectPt,
}

#[derive(Debug, Default)]
pub struct CanvasUiState {
    pub hovered_block: Option<BlockId>,
    pub prewarmed_block: Option<BlockId>,
    pub toolbar_anchor: Option<FloatingToolbarAnchor>,
    pub resize_drag: Option<ActiveResizeDrag>,
    pub text_drag_selecting: bool,
    pub canvas_pan_dragging: bool,
    pub pan_drag_distance_px: f32,
    pub marquee_start_page: Option<PagePoint>,
    pub marquee_current_page: Option<PagePoint>,
    pub region_erase_only_mode: bool,
}

pub enum CanvasEvent {
    RequestCleanSurface {
        block_id: BlockId,
        is_hover_prewarm: bool,
    },
    RequestCleanSurfaceWithScanParams {
        block_id: BlockId,
        params: ScanRepairParams,
    },
    RevisionChanged,
    RequestRegionRepair {
        page_rect: RectPt,
        erase_only: bool,
    },
    TriggerAiFontSynthesis,
    OpenAiFontSettings,
    StatusNotice(String),
}

pub struct CanvasRenderContext<'a> {
    pub session: &'a mut DocumentSession,
    pub page_index: u32,
    pub page_box_spec: PageBoxSpec,
    pub active_tool: ActiveTool,
    pub input_blocked: bool,
    pub viewport: &'a mut ViewportState,
    pub editor: &'a mut ParagraphEditingSession,
    pub catalog: &'a mut FontCatalog,
    pub available_families: &'a [(String, String, bool)],
    pub base_page_tex: Option<&'a egui::TextureHandle>,
    pub original_page_tex: Option<&'a egui::TextureHandle>,
    pub active_clean_tex: Option<(BlockId, &'a egui::TextureHandle)>,
    pub prewarmed_clean_tex: Option<(BlockId, &'a egui::TextureHandle)>,
    pub page_glyph_atlas: Option<&'a pdf_core::scan::PageGlyphAtlas>,
    pub ai_provider_badge: &'a str,
    pub ai_synth_inflight: bool,
    pub state: &'a mut CanvasUiState,
    pub tokens: ThemeTokens,
}

impl<'a> CanvasRenderContext<'a> {
    fn clean_tex_for(&self, block_id: BlockId) -> Option<&'a egui::TextureHandle> {
        if let Some((aid, tex)) = self.active_clean_tex {
            if aid == block_id {
                return Some(tex);
            }
        }
        if let Some((pid, tex)) = self.prewarmed_clean_tex {
            if pid == block_id {
                return Some(tex);
            }
        }
        None
    }
}

pub fn render_document_canvas(
    ui: &mut egui::Ui,
    c: &mut CanvasRenderContext<'_>,
) -> Vec<CanvasEvent> {
    let mut events = Vec::new();
    let canvas_rect = ui.available_rect_before_wrap();
    let (resp, painter) = ui.allocate_painter(canvas_rect.size(), egui::Sense::click_and_drag());

    painter.rect_filled(canvas_rect, egui::CornerRadius::ZERO, c.tokens.canvas_backdrop);

    let ppp = ui.ctx().pixels_per_point();
    let (pw_pt, ph_pt) = ViewportState::display_dimensions_pt(c.page_box_spec);
    if c.viewport.needs_initial_fit && canvas_rect.width() > 80.0 && canvas_rect.height() > 80.0 {
        c.viewport
            .fit_page_in_canvas(canvas_rect.size(), pw_pt, ph_pt);
    }

    // M5: Immediately clear stale toolbar anchor when editor is inactive & clear drag flags on pointer release!
    if !c.editor.is_active() {
        c.state.toolbar_anchor = None;
    }
    if c.input_blocked || !ui.input(|i| i.pointer.primary_down()) {
        if c.state.resize_drag.take().is_some() && c.editor.is_active() {
            c.editor.phase = EditorSessionPhase::Editing;
        }
        c.state.text_drag_selecting = false;
        c.state.canvas_pan_dragging = false;
        c.state.pan_drag_distance_px = 0.0;
    }

    let pointer_pos = ui.input(|i| i.pointer.interact_pos());
    let press_origin = ui.input(|i| i.pointer.press_origin()).or(pointer_pos);
    let pointer_delta = ui.input(|i| i.pointer.delta());
    if !c.input_blocked && pointer_delta.length_sq() > 0.25 {
        c.editor.on_pointer_moved();
    }

    // 1. Pan & Cursor-Anchored Zoom on Canvas
    if !c.input_blocked && resp.hovered() {
        let (scroll_delta, zoom_delta, modifiers, space_down, middle_down) = ui.input(|i| {
            (
                i.smooth_scroll_delta,
                i.zoom_delta(),
                i.modifiers,
                i.key_down(egui::Key::Space),
                i.pointer.button_down(egui::PointerButton::Middle),
            )
        });

        if (zoom_delta - 1.0).abs() > 1e-3 {
            let anchor = egui::pos2(
                pointer_pos.unwrap_or(canvas_rect.center()).x - canvas_rect.min.x,
                pointer_pos.unwrap_or(canvas_rect.center()).y - canvas_rect.min.y,
            );
            c.viewport
                .zoom_around_screen_point(zoom_delta as f64, anchor);
            c.viewport.needs_initial_fit = false;
        } else if (modifiers.ctrl || modifiers.command) && scroll_delta.y.abs() > 0.1 {
            let factor = (scroll_delta.y as f64 * 0.0018).exp();
            let anchor = egui::pos2(
                pointer_pos.unwrap_or(canvas_rect.center()).x - canvas_rect.min.x,
                pointer_pos.unwrap_or(canvas_rect.center()).y - canvas_rect.min.y,
            );
            c.viewport.zoom_around_screen_point(factor, anchor);
            c.viewport.needs_initial_fit = false;
        } else if modifiers.shift && scroll_delta.y.abs() > 0.1 && scroll_delta.x.abs() < 0.1 {
            c.viewport.pan_offset.x += scroll_delta.y;
        } else if scroll_delta.length_sq() > 0.1 {
            c.viewport.pan_offset += scroll_delta;
        }

        let hand_panning = c.active_tool == ActiveTool::HandPan
            || middle_down
            || (space_down && !c.editor.is_active());
        if hand_panning {
            ui.ctx().set_cursor_icon(if resp.dragged() {
                egui::CursorIcon::Grabbing
            } else {
                egui::CursorIcon::Grab
            });
            if resp.dragged() {
                c.viewport.pan_offset += resp.drag_delta();
            }
        }
    }

    c.viewport.clamp_pan(canvas_rect.size(), pw_pt, ph_pt);

    let xform = c
        .viewport
        .build_page_transform(canvas_rect.min, c.page_box_spec, ppp);
    let page_screen_rect =
        ViewportState::page_rect_to_screen(&xform, RectPt::new(0.0, 0.0, pw_pt, ph_pt));

    let space_pan = ui.input(|i| i.key_down(egui::Key::Space)) && !c.editor.is_active();
    let middle_pan = ui.input(|i| i.pointer.button_down(egui::PointerButton::Middle));
    let is_panning_mode = c.active_tool == ActiveTool::HandPan || space_pan || middle_pan;

    // 2. B7: Resolve hover, resize, clicks & active-block transitions BEFORE selecting Layer 1 vs Layer 2
    // so clicking a pre-warmed block swaps Layer 2 and Layer 3 atomically on Frame 0!
    c.state.hovered_block = None;
    if !c.input_blocked
        && !c.viewport.comparing_original
        && !is_panning_mode
        && c.active_tool == ActiveTool::Edit
    {
        if resp.hovered() {
            if let Some(pos) = pointer_pos {
                let pt = ViewportState::screen_pos_to_page(&xform, pos);
                for blk in c.session.blocks_on_page(c.page_index).into_iter().rev() {
                    if blk.geometry.page_bounds().expand(2.5).contains(pt) {
                        c.state.hovered_block = Some(blk.id);
                        break;
                    }
                }
            }
        }

        let mut pointer_captured_by_handle = false;
        if c.editor.is_active() && c.editor.page_index == c.page_index {
            let cur_frame_scr =
                ViewportState::page_rect_to_screen(&xform, c.editor.draft_geometry.page_bounds());
            let handles = compute_adaptive_handles(cur_frame_scr, c.editor.actively_typing);

            if resp.hovered() {
                if let Some(pos) = pointer_pos {
                    if let Some(hit_h) = handles.iter().find(|h| h.hit_rect.contains(pos)) {
                        ui.ctx().set_cursor_icon(hit_h.kind.cursor_icon());
                        pointer_captured_by_handle = true;
                    }
                }
            }
            // M4: Classify resize gesture strictly from `press_origin` so fast drags never miss small handles!
            if c.state.resize_drag.is_none() && resp.drag_started_by(egui::PointerButton::Primary) {
                if let Some(origin) = press_origin {
                    if let Some(hit_h) = handles.iter().find(|h| h.hit_rect.contains(origin)) {
                        pointer_captured_by_handle = true;
                        c.editor.record_external_geometry_checkpoint();
                        c.editor.phase = EditorSessionPhase::Resizing;
                        c.state.resize_drag = Some(ActiveResizeDrag {
                            handle: hit_h.kind,
                            start_pointer_page: ViewportState::screen_pos_to_page(&xform, origin),
                            start_rect_page: c.editor.draft_geometry.page_bounds(),
                        });
                    }
                }
            }

            if let (Some(drag), Some(pos)) = (c.state.resize_drag, pointer_pos) {
                pointer_captured_by_handle = true;
                ui.ctx().set_cursor_icon(drag.handle.cursor_icon());
                let now_pt = ViewportState::screen_pos_to_page(&xform, pos);
                let dx = now_pt.x - drag.start_pointer_page.x;
                let dy = now_pt.y - drag.start_pointer_page.y;
                let mut r = drag.start_rect_page;
                match drag.handle {
                    ResizeHandleKind::MoveGrip => {
                        r.x0 += dx;
                        r.x1 += dx;
                        r.y0 += dy;
                        r.y1 += dy;
                    }
                    ResizeHandleKind::East => r.x1 = (r.x1 + dx).max(r.x0 + 28.0),
                    ResizeHandleKind::West => r.x0 = (r.x0 + dx).min(r.x1 - 28.0),
                    ResizeHandleKind::South => r.y1 = (r.y1 + dy).max(r.y0 + 14.0),
                    ResizeHandleKind::North => r.y0 = (r.y0 + dy).min(r.y1 - 14.0),
                    ResizeHandleKind::SouthEast => {
                        r.x1 = (r.x1 + dx).max(r.x0 + 28.0);
                        r.y1 = (r.y1 + dy).max(r.y1 - r.y1 + r.y0 + 14.0);
                    }
                    ResizeHandleKind::NorthEast => {
                        r.x1 = (r.x1 + dx).max(r.x0 + 28.0);
                        r.y0 = (r.y0 + dy).min(r.y1 - 14.0);
                    }
                    ResizeHandleKind::SouthWest => {
                        r.x0 = (r.x0 + dx).min(r.x1 - 28.0);
                        r.y1 = (r.y1 + dy).max(r.y0 + 14.0);
                    }
                    ResizeHandleKind::NorthWest => {
                        r.x0 = (r.x0 + dx).min(r.x1 - 28.0);
                        r.y0 = (r.y0 + dy).min(r.y1 - 14.0);
                    }
                }
                if drag.handle == ResizeHandleKind::SouthEast {
                    r.y1 = (drag.start_rect_page.y1 + dy).max(r.y0 + 14.0);
                }
                c.editor
                    .update_geometry_live(ParagraphGeometry::from_page_rect(r), c.catalog);
                if resp.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
                    c.state.resize_drag = None;
                    c.editor.phase = EditorSessionPhase::Editing;
                }
            }
        }

        let pointer_in_toolbar = c.editor.is_active()
            && pointer_pos.is_some_and(|pos| {
                c.state
                    .toolbar_anchor
                    .is_some_and(|a| a.rect.expand(8.0).contains(pos))
            });

        if !pointer_captured_by_handle && !pointer_in_toolbar {
            let inside_active_editor_now = pointer_pos.is_some_and(|pos| {
                c.editor.is_active()
                    && c.editor.page_index == c.page_index
                    && c.editor
                        .draft_geometry
                        .page_bounds()
                        .expand(4.0)
                        .contains(ViewportState::screen_pos_to_page(&xform, pos))
            });
            let inside_active_editor_at_press = press_origin.is_some_and(|pos| {
                c.editor.is_active()
                    && c.editor.page_index == c.page_index
                    && c.editor
                        .draft_geometry
                        .page_bounds()
                        .expand(4.0)
                        .contains(ViewportState::screen_pos_to_page(&xform, pos))
            });

            if resp.drag_started_by(egui::PointerButton::Primary) {
                if inside_active_editor_at_press {
                    if let Some(origin) = press_origin {
                        let pt = ViewportState::screen_pos_to_page(&xform, origin);
                        let shift = ui.input(|i| i.modifiers.shift);
                        c.editor.place_caret_from_page_point(pt, shift);
                        c.state.text_drag_selecting = true;
                        c.state.canvas_pan_dragging = false;
                        c.state.pan_drag_distance_px = 0.0;
                    }
                } else {
                    c.state.canvas_pan_dragging = true;
                    c.state.text_drag_selecting = false;
                    c.state.pan_drag_distance_px = 0.0;
                }
            }

            if c.state.canvas_pan_dragging && resp.dragged_by(egui::PointerButton::Primary) {
                let d = resp.drag_delta();
                c.state.pan_drag_distance_px += d.length();
                c.viewport.pan_offset += d;
                c.viewport.clamp_pan(canvas_rect.size(), pw_pt, ph_pt);
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            }

            if c.state.text_drag_selecting && resp.dragged_by(egui::PointerButton::Primary) {
                if let Some(pos) = pointer_pos {
                    let pt = ViewportState::screen_pos_to_page(&xform, pos);
                    c.editor.place_caret_from_page_point(pt, true);
                }
            }

            let finished_pan_drag = c.state.canvas_pan_dragging && c.state.pan_drag_distance_px > 4.0;

            if resp.triple_clicked() && c.editor.is_active() {
                c.editor.select_all_paragraph();
            } else if resp.double_clicked() && !finished_pan_drag {
                if let Some(pos) = pointer_pos {
                    let pt = ViewportState::screen_pos_to_page(&xform, pos);
                    if inside_active_editor_now {
                        c.editor.select_word_at_caret();
                    } else if c.state.hovered_block.is_none()
                        && RectPt::new(0.0, 0.0, pw_pt, ph_pt).contains(pt)
                    {
                        let new_rect = RectPt::new(
                            pt.x.clamp(24.0, (pw_pt - 160.0).max(24.0)),
                            (pt.y - 8.0).clamp(16.0, (ph_pt - 36.0).max(16.0)),
                            (pt.x + 220.0).min(pw_pt - 24.0),
                            (pt.y + 26.0).min(ph_pt - 16.0),
                        );
                        // R2-M5: If currently composing IME, queue ProvisionalInsert continuation instead of wiping draft!
                        if c.editor.is_active() && c.editor.ime.is_composing() {
                            c.editor.pending_ime_transition =
                                Some(PendingImeTransition::ProvisionalInsert {
                                    page_index: c.page_index,
                                    rect: new_rect,
                                });
                            events.push(CanvasEvent::StatusNotice(
                                "确认当前输入法候选词后将自动插入新文本框".into(),
                            ));
                        } else {
                            if c.editor.is_active() {
                                if c.editor.commit_to_document(c.session).is_some() {
                                    events.push(CanvasEvent::RevisionChanged);
                                }
                            }
                            c.editor
                                .begin_provisional_insert(c.page_index, new_rect, c.catalog);
                            c.state.toolbar_anchor = None;
                        }
                    }
                }
            } else if resp.clicked_by(egui::PointerButton::Primary) && !finished_pan_drag {
                if let Some(pos) = pointer_pos {
                    let pt = ViewportState::screen_pos_to_page(&xform, pos);
                    let shift = ui.input(|i| i.modifiers.shift);

                    if inside_active_editor_now {
                        c.editor.place_caret_from_page_point(pt, shift);
                    } else if let Some(target_id) = c.state.hovered_block {
                        let cap = c.session.block(target_id).map(|b| b.capability);
                        match cap {
                            Some(cap) if cap.is_directly_editable() => {
                                if c.editor.is_active()
                                    && c.editor.active_block != Some(target_id)
                                {
                                    if c.editor.ime.is_composing() {
                                        c.editor.pending_ime_transition =
                                            Some(PendingImeTransition::SwitchToBlock {
                                                block_id: target_id,
                                                caret_pt: pt,
                                            });
                                        events.push(CanvasEvent::StatusNotice(
                                            "确认当前输入法候选词后将自动切换至目标段落".into(),
                                        ));
                                    } else {
                                        let changed =
                                            c.editor.commit_to_document(c.session).is_some();
                                        if changed {
                                            events.push(CanvasEvent::RevisionChanged);
                                        }
                                        c.editor.begin_editing(c.session, target_id, c.catalog);
                                        if !changed && c.clean_tex_for(target_id).is_some() {
                                            c.editor.notify_clean_surface_ready(target_id);
                                        }
                                        // R2-M4: Always emit active-surface promotion request (including cache hits)!
                                        events.push(CanvasEvent::RequestCleanSurface {
                                            block_id: target_id,
                                            is_hover_prewarm: false,
                                        });
                                        c.state.toolbar_anchor = None;
                                        c.editor.place_caret_from_page_point(pt, false);
                                    }
                                } else if !c.editor.is_active() {
                                    c.editor.begin_editing(c.session, target_id, c.catalog);
                                    if c.clean_tex_for(target_id).is_some() {
                                        c.editor.notify_clean_surface_ready(target_id);
                                    }
                                    // R2-M4: Always emit active-surface promotion request (including cache hits)!
                                    events.push(CanvasEvent::RequestCleanSurface {
                                        block_id: target_id,
                                        is_hover_prewarm: false,
                                    });
                                    c.state.toolbar_anchor = None;
                                    c.editor.place_caret_from_page_point(pt, false);
                                }
                            }
                            Some(EditCapability::ManualRegionOnly) => {
                                events.push(CanvasEvent::StatusNotice(
                                    "此区域为旋转/转曲或自定义编码文字，请切换顶部「框选修复」工具进行识别或背景修复"
                                        .into(),
                                ));
                            }
                            Some(EditCapability::ViewOnly) => {
                                events.push(CanvasEvent::StatusNotice(
                                    "此文字用作 PDF 蒙版裁剪路径 (Tr=4..7)，为保护版面已设为只读".into(),
                                ));
                            }
                            _ => {}
                        }
                    } else if c.editor.is_active() {
                        // R2-M5: Never cancel IME preedit on click-away! Queue CommitDraft continuation until OS IME commits.
                        if c.editor.ime.is_composing() {
                            c.editor.pending_ime_transition =
                                Some(PendingImeTransition::CommitDraft);
                            events.push(CanvasEvent::StatusNotice(
                                "确认当前输入法候选词后将自动完成段落修改".into(),
                            ));
                        } else {
                            if c.editor.click_empty_canvas(c.session).is_some() {
                                events.push(CanvasEvent::RevisionChanged);
                            }
                            c.state.toolbar_anchor = None;
                        }
                    }
                }
            }

            if resp.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
                c.state.text_drag_selecting = false;
                c.state.canvas_pan_dragging = false;
                c.state.pan_drag_distance_px = 0.0;
            }
        }
    }

    // 3. Paper Presentation & Atomic Layer 1 / Layer 2 Selection (computed AFTER click transitions!)
    for (spread, alpha) in [(10.0f32, 22u8), (4.0, 38), (1.5, 52)] {
        painter.rect_filled(
            page_screen_rect
                .expand(spread)
                .translate(egui::vec2(0.0, spread * 0.45)),
            egui::CornerRadius::same(3),
            egui::Color32::from_black_alpha(if c.tokens.is_dark { alpha + 35 } else { alpha }),
        );
    }
    painter.rect_filled(page_screen_rect, egui::CornerRadius::ZERO, egui::Color32::WHITE);

    let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    let mut painted_clean_surface = false;
    if c.viewport.comparing_original {
        if let Some(orig_tex) = c.original_page_tex {
            painter.image(orig_tex.id(), page_screen_rect, uv, egui::Color32::WHITE);
        } else if let Some(base_tex) = c.base_page_tex {
            // M3: Dim current page while original render is in flight — never mislabel edited pixels as original!
            painter.image(
                base_tex.id(),
                page_screen_rect,
                uv,
                egui::Color32::from_gray(225),
            );
        }
    } else {
        if c.editor.should_paint_replacement_glyphs() {
            if let Some(active_id) = c.editor.active_block {
                if let Some(clean_tex) = c.clean_tex_for(active_id) {
                    painter.image(clean_tex.id(), page_screen_rect, uv, egui::Color32::WHITE);
                    painted_clean_surface = true;
                }
            }
        }
        if !painted_clean_surface {
            if let Some(base_tex) = c.base_page_tex {
                painter.image(base_tex.id(), page_screen_rect, uv, egui::Color32::WHITE);
            }
        }
    }

    painter.rect_stroke(
        page_screen_rect,
        egui::CornerRadius::ZERO,
        egui::Stroke::new(1.0, c.tokens.hairline_border),
        egui::StrokeKind::Outside,
    );

    if c.viewport.comparing_original {
        let badge_label = if c.original_page_tex.is_some() {
            "原稿对比中（未丢失草稿）"
        } else {
            "⟳ 正在加载原始未修改页面…"
        };
        let badge_rect = egui::Rect::from_min_size(
            egui::pos2(canvas_rect.max.x - 224.0, canvas_rect.min.y + 16.0),
            egui::vec2(204.0, 32.0),
        );
        painter.rect_filled(
            badge_rect,
            egui::CornerRadius::same(16),
            c.tokens.surface_elevated,
        );
        painter.rect_stroke(
            badge_rect,
            egui::CornerRadius::same(16),
            egui::Stroke::new(1.2, c.tokens.scan_accent),
            egui::StrokeKind::Outside,
        );
        painter.text(
            badge_rect.center(),
            egui::Align2::CENTER_CENTER,
            badge_label,
            egui::FontId::new(12.5, egui::FontFamily::Proportional),
            c.tokens.scan_accent,
        );
        return events;
    }

    if is_panning_mode {
        if c.editor.is_active() && c.editor.page_index == c.page_index {
            c.editor.paint_layer3_and_emit_ime(
                ui,
                &xform,
                c.catalog,
                c.tokens,
                painted_clean_surface,
                c.page_glyph_atlas,
            );
        }
        return events;
    }

    // 4. `框选修复` (Marquee Region OCR / Background Erasure)
    if c.active_tool == ActiveTool::RegionRepair {
        if !c.input_blocked && resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        if !c.input_blocked && resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(origin) = press_origin {
                if c.editor.is_active() && !c.editor.ime.is_composing() {
                    if c.editor.commit_to_document(c.session).is_some() {
                        events.push(CanvasEvent::RevisionChanged);
                    }
                }
                let pt = ViewportState::screen_pos_to_page(&xform, origin);
                c.state.marquee_start_page = Some(pt);
                c.state.marquee_current_page = Some(
                    pointer_pos
                        .map(|p| ViewportState::screen_pos_to_page(&xform, p))
                        .unwrap_or(pt),
                );
            }
        }
        if resp.dragged_by(egui::PointerButton::Primary) {
            if let Some(pos) = pointer_pos {
                c.state.marquee_current_page =
                    Some(ViewportState::screen_pos_to_page(&xform, pos));
            }
        }
        if let (Some(p0), Some(p1)) = (c.state.marquee_start_page, c.state.marquee_current_page) {
            let r_pt = RectPt::new(p0.x, p0.y, p1.x, p1.y);
            let r_scr = ViewportState::page_rect_to_screen(&xform, r_pt);
            painter.rect_filled(
                r_scr,
                egui::CornerRadius::same(3),
                egui::Color32::from_rgba_unmultiplied(0xF5, 0x9E, 0x0B, 38),
            );
            painter.rect_stroke(
                r_scr,
                egui::CornerRadius::same(3),
                egui::Stroke::new(1.5, c.tokens.scan_accent),
                egui::StrokeKind::Outside,
            );
            if resp.drag_stopped() {
                c.state.marquee_start_page = None;
                c.state.marquee_current_page = None;
                // R2-M7: Intersect marquee strictly with effective page bounds; reject off-page selections!
                let page_domain = RectPt::new(0.0, 0.0, pw_pt.max(1.0), ph_pt.max(1.0));
                if let Some(clipped) = r_pt.intersection(&page_domain) {
                    if clipped.width() >= 8.0 && clipped.height() >= 6.0 {
                        events.push(CanvasEvent::RequestRegionRepair {
                            page_rect: clipped,
                            erase_only: c.state.region_erase_only_mode,
                        });
                    }
                } else {
                    events.push(CanvasEvent::StatusNotice(
                        "框选区域位于页面外部，请在白色页面区域内框选".into(),
                    ));
                }
            }
        }
        return events;
    }

    // 5. Paint subtle discoverable editable-region guides, hover outline & pre-warm hover clean surface!
    if !c.viewport.comparing_original && !c.editor.actively_typing {
        for blk in c.session.blocks_on_page(c.page_index) {
            if Some(blk.id) == c.editor.active_block
                || Some(blk.id) == c.state.hovered_block
                || !blk.capability.is_directly_editable()
            {
                continue;
            }
            let r_scr = ViewportState::page_rect_to_screen(&xform, blk.geometry.page_bounds());
            let guide_col = if blk.capability == EditCapability::ScanEditable {
                c.tokens.scan_accent.gamma_multiply(0.28)
            } else {
                c.tokens.vector_accent.gamma_multiply(0.16)
            };
            painter.rect_stroke(
                r_scr.expand(1.5),
                egui::CornerRadius::same(2),
                egui::Stroke::new(0.8, guide_col),
                egui::StrokeKind::Outside,
            );
        }
    }

    if let Some(hid) = c.state.hovered_block {
        if Some(hid) != c.editor.active_block {
            if let Some(blk) = c.session.block(hid) {
                let r_scr = ViewportState::page_rect_to_screen(&xform, blk.geometry.page_bounds());
                let (color, cursor) = match blk.capability {
                    EditCapability::NativeEditable
                    | EditCapability::NativeEditableWithSubstitution => {
                        (c.tokens.vector_accent, egui::CursorIcon::Text)
                    }
                    EditCapability::ScanEditable => (c.tokens.scan_accent, egui::CursorIcon::Text),
                    EditCapability::ManualRegionOnly | EditCapability::ViewOnly => {
                        (c.tokens.text_muted, egui::CursorIcon::NotAllowed)
                    }
                };
                if resp.hovered() && c.state.resize_drag.is_none() && !c.state.canvas_pan_dragging {
                    ui.ctx().set_cursor_icon(cursor);
                }
                painter.rect_filled(
                    r_scr.expand(2.0),
                    egui::CornerRadius::same(3),
                    color.gamma_multiply(0.08),
                );
                painter.rect_stroke(
                    r_scr.expand(2.0),
                    egui::CornerRadius::same(3),
                    egui::Stroke::new(1.3, color.gamma_multiply(0.85)),
                    egui::StrokeKind::Outside,
                );
                if blk.capability.is_directly_editable() && c.state.prewarmed_block != Some(hid) {
                    c.state.prewarmed_block = Some(hid);
                    events.push(CanvasEvent::RequestCleanSurface {
                        block_id: hid,
                        is_hover_prewarm: true,
                    });
                }
            }
        }
    } else if resp.hovered()
        && !is_panning_mode
        && c.state.resize_drag.is_none()
        && !c.state.canvas_pan_dragging
        && !c.editor.is_active()
    {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }

    // 6. Process Keyboard & Chinese IME Events ONLY when no blocking modal, popup menu, or toolbar widget owns keyboard input (fixes B1 & M6!)
    let external_widget_owns_keys = c.input_blocked
        || ui.ctx().egui_wants_keyboard_input()
        || egui::Popup::is_any_open(ui.ctx())
        || c.editor.phase == EditorSessionPhase::ToolbarInteraction;
    if !external_widget_owns_keys && c.editor.is_active() && c.editor.page_index == c.page_index {
        let (raw_events, now_sec) = ui.input(|i| (i.events.clone(), i.time));
        for ev in &raw_events {
            match ev {
                egui::Event::Ime(ime_ev) => {
                    let is_commit_event = matches!(ime_ev, egui::ImeEvent::Commit(_));
                    c.editor.handle_ime_event(ime_ev, c.catalog);
                    // R2-M5 & R3-B1: Execute deferred transition ONLY after `ImeEvent::Commit` resolves composition!
                    if is_commit_event {
                        if let Some(cont) = c.editor.take_ready_ime_transition() {
                            match cont {
                                PendingImeTransition::CommitDraft => {
                                    if c.editor.commit_to_document(c.session).is_some() {
                                        events.push(CanvasEvent::RevisionChanged);
                                    }
                                    c.state.toolbar_anchor = None;
                                }
                                PendingImeTransition::SwitchToBlock { block_id, caret_pt } => {
                                    if c.editor.commit_to_document(c.session).is_some() {
                                        events.push(CanvasEvent::RevisionChanged);
                                    }
                                    c.editor.begin_editing(c.session, block_id, c.catalog);
                                    events.push(CanvasEvent::RequestCleanSurface {
                                        block_id,
                                        is_hover_prewarm: false,
                                    });
                                    c.editor.place_caret_from_page_point(caret_pt, false);
                                    c.state.toolbar_anchor = None;
                                }
                                PendingImeTransition::ProvisionalInsert { page_index, rect } => {
                                    if c.editor.commit_to_document(c.session).is_some() {
                                        events.push(CanvasEvent::RevisionChanged);
                                    }
                                    c.editor.begin_provisional_insert(page_index, rect, c.catalog);
                                    c.state.toolbar_anchor = None;
                                }
                            }
                        }
                    }
                }
                egui::Event::Text(txt) => {
                    c.editor.handle_text_insert(txt, now_sec, c.catalog);
                }
                egui::Event::Paste(pasted) => {
                    // N2: Preserve normalized multiline paragraph breaks on paste!
                    c.editor.handle_paste_text(pasted, c.catalog);
                }
                egui::Event::Copy => {
                    if let Some(sel) = c.editor.selected_text() {
                        ui.ctx().copy_text(sel.to_string());
                    }
                }
                egui::Event::Cut => {
                    if let Some(sel) = c.editor.selected_text() {
                        ui.ctx().copy_text(sel.to_string());
                        let _ = c.editor.handle_key_press(
                            egui::Key::Backspace,
                            egui::Modifiers::NONE,
                            c.session,
                            c.catalog,
                        );
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    let prev_scan = c.editor.draft_scan_params;
                    if c.editor
                        .handle_key_press(*key, *modifiers, c.session, c.catalog)
                        .is_some()
                    {
                        events.push(CanvasEvent::RevisionChanged);
                        c.state.toolbar_anchor = None;
                    } else if c.editor.is_active()
                        && c.editor.engine == BlockEngineKind::ScannedImage
                        && c.editor.draft_scan_params != prev_scan
                    {
                        if let Some(bid) = c.editor.active_block {
                            events.push(CanvasEvent::RequestCleanSurfaceWithScanParams {
                                block_id: bid,
                                params: c.editor.draft_scan_params,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 7. Paint Layer 3 Glyphs, Adaptive Handles, Stable Floating Toolbar & Overflow Action Bar
    if c.editor.is_active() && c.editor.page_index == c.page_index {
        let frame_screen = c.editor.paint_layer3_and_emit_ime(
            ui,
            &xform,
            c.catalog,
            c.tokens,
            painted_clean_surface,
            c.page_glyph_atlas,
        );

        let handles = compute_adaptive_handles(frame_screen, c.editor.actively_typing);
        let accent = if c.editor.engine == BlockEngineKind::ScannedImage {
            c.tokens.scan_accent
        } else {
            c.tokens.vector_accent
        };
        for h in &handles {
            ui.painter().rect_filled(
                h.visual_rect,
                egui::CornerRadius::same(if h.kind == ResizeHandleKind::MoveGrip {
                    4
                } else {
                    2
                }),
                c.tokens.surface_elevated,
            );
            ui.painter().rect_stroke(
                h.visual_rect,
                egui::CornerRadius::same(if h.kind == ResizeHandleKind::MoveGrip {
                    4
                } else {
                    2
                }),
                egui::Stroke::new(1.4, accent),
                egui::StrokeKind::Outside,
            );
        }

        if !c.input_blocked {
            let tb_size = if c.editor.engine == BlockEngineKind::ScannedImage {
                egui::vec2(960.0, 44.0)
            } else {
                egui::vec2(690.0, 44.0)
            };
            let anchor = c.state.toolbar_anchor.get_or_insert_with(|| {
                FloatingToolbarAnchor::compute_initial(frame_screen, canvas_rect, tb_size)
            });
            let lock_tb = c.editor.actively_typing
                || c.editor.phase == EditorSessionPhase::Composing
                || c.editor.phase == EditorSessionPhase::ToolbarInteraction;
            anchor.update_for_frame(frame_screen, canvas_rect, lock_tb);
            let anchor_snapshot = *anchor;

            let primary = c.editor.primary_span();
            let props = ToolbarRenderProps {
                engine: c.editor.engine,
                font_match: c.editor.font_match.as_ref(),
                available_families: c.available_families,
                current_family: &primary.font_family,
                font_size_pt: primary.font_size_pt,
                bold: primary.bold,
                italic: primary.italic,
                color: primary.color,
                alignment: c.editor.draft_alignment,
                scan_params: c.editor.draft_scan_params,
                has_synthesized_patch: c.editor.active_draft_synthesized_patch().is_some(),
                ai_provider_badge: c.ai_provider_badge,
                ai_synth_inflight: c.ai_synth_inflight,
                ocr_confidence: c.editor.ocr_confidence,
                tokens: c.tokens,
            };
            let (mut tb_actions, interacting) =
                render_floating_toolbar(ui.ctx(), &anchor_snapshot, &props);
            if interacting && c.editor.phase != EditorSessionPhase::Composing {
                c.editor.phase = EditorSessionPhase::ToolbarInteraction;
            } else if !interacting && c.editor.phase == EditorSessionPhase::ToolbarInteraction {
                c.editor.phase = EditorSessionPhase::Editing;
            }

            if let Some(ov) = c.editor.current_layout().and_then(|l| l.overflow) {
                let cur_bounds = c.editor.draft_geometry.page_bounds();
                let expanded_probe = RectPt::new(
                    cur_bounds.x0,
                    cur_bounds.y1,
                    cur_bounds.x1,
                    cur_bounds.y0 + ov.required_height_pt + 6.0,
                );
                let has_collision_below = c
                    .session
                    .blocks_on_page(c.page_index)
                    .into_iter()
                    .any(|b| {
                        Some(b.id) != c.editor.active_block
                            && b.geometry.page_bounds().intersects(&expanded_probe)
                    });
                if let Some(ov_act) = render_overflow_action_bar(
                    ui.ctx(),
                    frame_screen,
                    canvas_rect,
                    ov,
                    has_collision_below,
                    c.tokens,
                ) {
                    tb_actions.push(ov_act);
                }
            }

            for act in tb_actions {
                match &act {
                    crate::floating_toolbar::ToolbarAction::TriggerAiFontSynthesis => {
                        events.push(CanvasEvent::TriggerAiFontSynthesis);
                        continue;
                    }
                    crate::floating_toolbar::ToolbarAction::OpenAiFontSettings => {
                        events.push(CanvasEvent::OpenAiFontSettings);
                        continue;
                    }
                    _ => {}
                }
                let prev_bg = (
                    c.editor.draft_scan_params.mask_dilation_px,
                    c.editor.draft_scan_params.protect_lines,
                    c.editor.draft_scan_params.grain_seed,
                );
                let new_scan_params = match &act {
                    crate::floating_toolbar::ToolbarAction::UpdateScanParams(p) => Some(*p),
                    _ => None,
                };
                if c.editor
                    .apply_toolbar_action(act, c.session, c.catalog)
                    .is_some()
                {
                    events.push(CanvasEvent::RevisionChanged);
                    c.state.toolbar_anchor = None;
                } else if let (Some(params), Some(bid)) = (new_scan_params, c.editor.active_block)
                {
                    let next_bg = (
                        params.mask_dilation_px,
                        params.protect_lines,
                        params.grain_seed,
                    );
                    if next_bg != prev_bg {
                        // M2: Regenerate live repaired background ONLY when background-affecting repair settings change!
                        events.push(CanvasEvent::RequestCleanSurfaceWithScanParams {
                            block_id: bid,
                            params,
                        });
                    }
                }
            }
        }
    }

    events
}
