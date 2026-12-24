use eframe::egui;
use pdf_core::document::{
    BlockContent, BlockEngineKind, BlockId, ColorRgba, DocumentSession, EditCapability, RichSpan,
    TextAlignment,
};
use pdf_core::geometry::{PageBoxSpec, PagePoint, ParagraphGeometry, RectPt};
use pdf_core::typography::FontCatalog;

use crate::commands::ActiveTool;
use crate::floating_toolbar::{
    compute_adaptive_handles, render_floating_toolbar, render_overflow_action_bar,
    FloatingToolbarAnchor, ResizeHandleKind, ToolbarRenderProps,
};
use crate::paragraph_editor::{EditorSessionPhase, ParagraphEditingSession};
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
    pub marquee_start_page: Option<PagePoint>,
    pub marquee_current_page: Option<PagePoint>,
    pub region_erase_only_mode: bool,
}

pub enum CanvasEvent {
    RequestCleanSurface(BlockId),
    RevisionChanged,
    RequestRegionRepair {
        page_rect: RectPt,
        erase_only: bool,
    },
    StatusNotice(String),
}

pub struct CanvasRenderContext<'a> {
    pub session: &'a mut DocumentSession,
    pub page_index: u32,
    pub page_box_spec: PageBoxSpec,
    pub active_tool: ActiveTool,
    pub viewport: &'a mut ViewportState,
    pub editor: &'a mut ParagraphEditingSession,
    pub catalog: &'a mut FontCatalog,
    pub available_families: &'a [(String, String, bool)],
    pub base_page_tex: Option<&'a egui::TextureHandle>,
    pub original_page_tex: Option<&'a egui::TextureHandle>,
    pub clean_surface_tex: Option<(BlockId, &'a egui::TextureHandle)>,
    pub state: &'a mut CanvasUiState,
    pub tokens: ThemeTokens,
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
    let pointer_pos = ui.input(|i| i.pointer.interact_pos());
    let pointer_delta = ui.input(|i| i.pointer.delta());
    if pointer_delta.length_sq() > 0.25 {
        c.editor.on_pointer_moved();
    }

    // 1. Pan & Cursor-Anchored Zoom on Canvas
    if resp.hovered() {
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
            let anchor = pointer_pos.unwrap_or(canvas_rect.center()) - canvas_rect.min.to_vec2();
            c.viewport
                .zoom_around_screen_point(zoom_delta as f64, anchor);
        } else if (modifiers.ctrl || modifiers.command) && scroll_delta.y.abs() > 0.1 {
            let factor = (scroll_delta.y as f64 * 0.0018).exp();
            let anchor = pointer_pos.unwrap_or(canvas_rect.center()) - canvas_rect.min.to_vec2();
            c.viewport
                .zoom_around_screen_point(factor, anchor);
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

    let xform = c
        .viewport
        .build_page_transform(canvas_rect.min, c.page_box_spec, ppp);
    let (pw_pt, ph_pt) = xform.page_dimensions_pt();
    let page_screen_rect =
        ViewportState::page_rect_to_screen(&xform, RectPt::new(0.0, 0.0, pw_pt, ph_pt));

    // 2. Paper Presentation (soft elevation shadow + crisp 1px physical border)
    for (spread, alpha) in [(10.0f32, 22u8), (4.0, 38), (1.5, 52)] {
        painter.rect_filled(
            page_screen_rect.expand(spread).translate(egui::vec2(0.0, spread * 0.45)),
            egui::CornerRadius::same(3),
            egui::Color32::from_black_alpha(if c.tokens.is_dark { alpha + 35 } else { alpha }),
        );
    }
    painter.rect_filled(page_screen_rect, egui::CornerRadius::ZERO, egui::Color32::WHITE);

    // 3. Layer 1 & Layer 2 Atomic Surface Selection
    let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    if c.viewport.comparing_original {
        if let Some(orig_tex) = c.original_page_tex.or(c.base_page_tex) {
            painter.image(orig_tex.id(), page_screen_rect, uv, egui::Color32::WHITE);
        }
    } else {
        let mut painted_clean = false;
        if c.editor.should_paint_replacement_glyphs() {
            if let (Some(active_id), Some((clean_id, clean_tex))) =
                (c.editor.active_block, c.clean_surface_tex)
            {
                if active_id == clean_id {
                    painter.image(clean_tex.id(), page_screen_rect, uv, egui::Color32::WHITE);
                    painted_clean = true;
                }
            }
        }
        if !painted_clean {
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

    // While holding `对比原稿`, hide all editing overlays and show comparison badge
    if c.viewport.comparing_original {
        let badge_rect = egui::Rect::from_min_size(
            egui::pos2(canvas_rect.max.x - 216.0, canvas_rect.min.y + 16.0),
            egui::vec2(196.0, 32.0),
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
            "👁 原稿对比中（未丢失草稿）",
            egui::FontId::new(12.5, egui::FontFamily::Proportional),
            c.tokens.scan_accent,
        );
        return events;
    }

    let space_pan = ui.input(|i| i.key_down(egui::Key::Space)) && !c.editor.is_active();
    let middle_pan = ui.input(|i| i.pointer.button_down(egui::PointerButton::Middle));
    if c.active_tool == ActiveTool::HandPan || space_pan || middle_pan {
        // Still paint active editor overlay read-only if user temporarily holds middle-mouse to pan
        if c.editor.is_active() && c.editor.page_index == c.page_index {
            c.editor
                .paint_layer3_and_emit_ime(ui, &xform, c.catalog, c.tokens);
        }
        return events;
    }

    // 4. `框选修复` (Marquee Region OCR / Background Erasure)
    if c.active_tool == ActiveTool::RegionRepair {
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        if resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = pointer_pos {
                if c.editor.is_active() {
                    if c.editor.commit_to_document(c.session).is_some() {
                        events.push(CanvasEvent::RevisionChanged);
                    }
                }
                let pt = ViewportState::screen_pos_to_page(&xform, pos);
                c.state.marquee_start_page = Some(pt);
                c.state.marquee_current_page = Some(pt);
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
                if r_pt.width() >= 8.0 && r_pt.height() >= 6.0 {
                    events.push(CanvasEvent::RequestRegionRepair {
                        page_rect: r_pt,
                        erase_only: c.state.region_erase_only_mode,
                    });
                }
            }
        }
        return events;
    }

    // 5. `编辑` Tool: Hit-test blocks, pre-warm hover clean surface, handle resize/move/caret/typing!
    c.state.hovered_block = None;
    if let Some(pos) = pointer_pos {
        let pt = ViewportState::screen_pos_to_page(&xform, pos);
        for blk in c.session.blocks_on_page(c.page_index).into_iter().rev() {
            if blk.geometry.page_bounds().expand(2.5).contains(pt) {
                c.state.hovered_block = Some(blk.id);
                break;
            }
        }
    }

    // Subtle hover outline + pre-warm Layer 2 clean surface on hover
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
                if resp.hovered() && c.state.resize_drag.is_none() {
                    ui.ctx().set_cursor_icon(cursor);
                }
                painter.rect_stroke(
                    r_scr.expand(2.0),
                    egui::CornerRadius::same(3),
                    egui::Stroke::new(1.0, color.gamma_multiply(0.65)),
                    egui::StrokeKind::Outside,
                );
                if blk.capability.is_directly_editable() && c.state.prewarmed_block != Some(hid) {
                    c.state.prewarmed_block = Some(hid);
                    events.push(CanvasEvent::RequestCleanSurface(hid));
                }
            }
        }
    }

    // Handle active paragraph resize/move handles BEFORE click-inside/outside hit-testing
    let mut pointer_captured_by_handle = false;
    if c.editor.is_active() && c.editor.page_index == c.page_index {
        let cur_frame_scr =
            ViewportState::page_rect_to_screen(&xform, c.editor.draft_geometry.page_bounds());
        let handles = compute_adaptive_handles(cur_frame_scr, c.editor.actively_typing);

        if let Some(pos) = pointer_pos {
            if let Some(hit_h) = handles.iter().find(|h| h.hit_rect.contains(pos)) {
                ui.ctx().set_cursor_icon(hit_h.kind.cursor_icon());
                pointer_captured_by_handle = true;
                if resp.drag_started_by(egui::PointerButton::Primary) {
                    c.editor.record_external_geometry_checkpoint();
                    c.editor.phase = EditorSessionPhase::Resizing;
                    c.state.resize_drag = Some(ActiveResizeDrag {
                        handle: hit_h.kind,
                        start_pointer_page: ViewportState::screen_pos_to_page(&xform, pos),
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
                    r.y1 = (r.y1 + dy).max(r.y0 + 14.0);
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
            c.editor
                .update_geometry_live(ParagraphGeometry::from_page_rect(r), c.catalog);
            if resp.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
                c.state.resize_drag = None;
                c.editor.phase = EditorSessionPhase::Editing;
            }
        }
    }

    // Primary mouse clicks / drags on canvas (when not clicking inside floating toolbar)
    let pointer_in_toolbar = pointer_pos.is_some_and(|pos| {
        c.state
            .toolbar_anchor
            .is_some_and(|a| a.rect.expand(8.0).contains(pos))
    });

    if !pointer_captured_by_handle && !pointer_in_toolbar {
        if resp.triple_clicked() && c.editor.is_active() {
            c.editor.select_all_paragraph();
        } else if resp.double_clicked() {
            if let Some(pos) = pointer_pos {
                let pt = ViewportState::screen_pos_to_page(&xform, pos);
                if c.editor.is_active()
                    && c.editor
                        .draft_geometry
                        .page_bounds()
                        .expand(4.0)
                        .contains(pt)
                {
                    c.editor.select_word_at_caret();
                } else if c.state.hovered_block.is_none()
                    && RectPt::new(0.0, 0.0, pw_pt, ph_pt).contains(pt)
                {
                    // Double-click blank page -> insert net-new vector paragraph & begin editing!
                    if c.editor.is_active() {
                        let _ = c.editor.commit_to_document(c.session);
                    }
                    let new_rect = RectPt::new(
                        pt.x.clamp(24.0, (pw_pt - 160.0).max(24.0)),
                        (pt.y - 8.0).clamp(16.0, (ph_pt - 36.0).max(16.0)),
                        (pt.x + 220.0).min(pw_pt - 24.0),
                        (pt.y + 26.0).min(ph_pt - 16.0),
                    );
                    let content = BlockContent::Text {
                        spans: vec![RichSpan {
                            text: String::new(),
                            font_family: "Microsoft YaHei".to_string(),
                            font_size_pt: 12.0,
                            color: ColorRgba::rgb(20, 24, 30),
                            bold: false,
                            italic: false,
                        }],
                        line_height_factor: 1.35,
                        alignment: TextAlignment::Left,
                        auto_shrink: false,
                    };
                    let (new_id, _) = c.session.insert_new_block(
                        c.page_index,
                        BlockEngineKind::NativeVector,
                        content,
                        ParagraphGeometry::from_page_rect(new_rect),
                    );
                    c.editor.begin_editing(c.session, new_id, c.catalog);
                    c.state.toolbar_anchor = None;
                    events.push(CanvasEvent::RevisionChanged);
                }
            }
        } else if resp.clicked_by(egui::PointerButton::Primary)
            || resp.drag_started_by(egui::PointerButton::Primary)
        {
            if let Some(pos) = pointer_pos {
                let pt = ViewportState::screen_pos_to_page(&xform, pos);
                let shift = ui.input(|i| i.modifiers.shift);

                if c.editor.is_active()
                    && c.editor.page_index == c.page_index
                    && c.editor
                        .draft_geometry
                        .page_bounds()
                        .expand(3.0)
                        .contains(pt)
                {
                    c.editor.place_caret_from_page_point(pt, shift);
                    c.state.text_drag_selecting = resp.drag_started_by(egui::PointerButton::Primary);
                } else if let Some(target_id) = c.state.hovered_block {
                    let cap = c.session.block(target_id).map(|b| b.capability);
                    match cap {
                        Some(cap) if cap.is_directly_editable() => {
                            if c.editor.is_active() && c.editor.active_block != Some(target_id) {
                                if c.editor.commit_to_document(c.session).is_some() {
                                    events.push(CanvasEvent::RevisionChanged);
                                }
                            }
                            if c.editor.active_block != Some(target_id) {
                                c.editor.begin_editing(c.session, target_id, c.catalog);
                                if c.clean_surface_tex.is_some_and(|(cid, _)| cid == target_id) {
                                    c.editor.notify_clean_surface_ready(target_id);
                                } else {
                                    events.push(CanvasEvent::RequestCleanSurface(target_id));
                                }
                                c.state.toolbar_anchor = None;
                            }
                            c.editor.place_caret_from_page_point(pt, false);
                            c.state.text_drag_selecting =
                                resp.drag_started_by(egui::PointerButton::Primary);
                        }
                        Some(EditCapability::ManualRegionOnly) => {
                            events.push(CanvasEvent::StatusNotice(
                                "此区域为曲线/转曲路径，请切换顶部「框选修复」工具进行识别或背景修复".into(),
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
                    if c.editor.click_empty_canvas(c.session).is_some() {
                        events.push(CanvasEvent::RevisionChanged);
                    }
                    c.state.toolbar_anchor = None;
                }
            }
        }

        if c.state.text_drag_selecting && resp.dragged_by(egui::PointerButton::Primary) {
            if let Some(pos) = pointer_pos {
                let pt = ViewportState::screen_pos_to_page(&xform, pos);
                c.editor.place_caret_from_page_point(pt, true);
            }
        }
        if resp.drag_stopped() {
            c.state.text_drag_selecting = false;
        }
    }

    // 6. Process Keyboard & Chinese IME Events for Active `ParagraphEditingSession`
    if c.editor.is_active() && c.editor.page_index == c.page_index {
        let (raw_events, now_sec) = ui.input(|i| (i.events.clone(), i.time));
        for ev in &raw_events {
            match ev {
                egui::Event::Ime(ime_ev) => {
                    c.editor.handle_ime_event(ime_ev, c.catalog);
                }
                egui::Event::Text(txt) => {
                    c.editor.handle_text_insert(txt, now_sec, c.catalog);
                }
                egui::Event::Paste(pasted) => {
                    c.editor.handle_text_insert(pasted, now_sec, c.catalog);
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
                    if c.editor
                        .handle_key_press(*key, *modifiers, c.session, c.catalog)
                        .is_some()
                    {
                        events.push(CanvasEvent::RevisionChanged);
                        c.state.toolbar_anchor = None;
                    }
                }
                _ => {}
            }
        }
    }

    // 7. Paint Layer 3 Glyphs, Adaptive Handles, Stable Floating Toolbar & Overflow Action Bar
    if c.editor.is_active() && c.editor.page_index == c.page_index {
        let frame_screen =
            c.editor
                .paint_layer3_and_emit_ime(ui, &xform, c.catalog, c.tokens);

        let handles = compute_adaptive_handles(frame_screen, c.editor.actively_typing);
        let accent = if c.editor.engine == BlockEngineKind::ScannedImage {
            c.tokens.scan_accent
        } else {
            c.tokens.vector_accent
        };
        for h in &handles {
            ui.painter().rect_filled(
                h.visual_rect,
                egui::CornerRadius::same(if h.kind == ResizeHandleKind::MoveGrip { 4 } else { 2 }),
                c.tokens.surface_elevated,
            );
            ui.painter().rect_stroke(
                h.visual_rect,
                egui::CornerRadius::same(if h.kind == ResizeHandleKind::MoveGrip { 4 } else { 2 }),
                egui::Stroke::new(1.4, accent),
                egui::StrokeKind::Outside,
            );
        }

        let tb_size = if c.editor.engine == BlockEngineKind::ScannedImage {
            egui::vec2(620.0, 42.0)
        } else {
            egui::vec2(510.0, 40.0)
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
                .any(|b| Some(b.id) != c.editor.active_block && b.geometry.page_bounds().intersects(&expanded_probe));
            if let Some(ov_act) = render_overflow_action_bar(
                ui.ctx(),
                frame_screen,
                ov,
                has_collision_below,
                c.tokens,
            ) {
                tb_actions.push(ov_act);
            }
        }

        for act in tb_actions {
            if c.editor
                .apply_toolbar_action(act, c.session, c.catalog)
                .is_some()
            {
                events.push(CanvasEvent::RevisionChanged);
                c.state.toolbar_anchor = None;
            }
        }
    }

    events
}
