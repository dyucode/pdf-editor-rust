use eframe::egui;
use pdf_core::document::{BlockEngineKind, ColorRgba, ScanRepairParams, TextAlignment};
use pdf_core::typography::{FontMatchQuality, FontMatchResult, OverflowInfo};

use crate::theme::ThemeTokens;

pub const TOOLBAR_HYSTERESIS_PT: f32 = 28.0;
pub const TOOLBAR_GAP_PT: f32 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarSlot {
    AboveFrame,
    BelowFrame,
    DockedTop,
}

#[derive(Debug, Clone, Copy)]
pub struct FloatingToolbarAnchor {
    pub slot: ToolbarSlot,
    pub rect: egui::Rect,
    pub locked: bool,
}

impl FloatingToolbarAnchor {
    pub fn compute_initial(
        frame_rect: egui::Rect,
        viewport_rect: egui::Rect,
        toolbar_size: egui::Vec2,
    ) -> Self {
        let max_allowed_w = (viewport_rect.width() - 16.0).max(120.0);
        let eff_size = egui::vec2(toolbar_size.x.min(max_allowed_w), toolbar_size.y);
        let min_x = viewport_rect.min.x + 8.0;
        let max_x = (viewport_rect.max.x - 8.0 - eff_size.x).max(min_x);
        let x = (frame_rect.center().x - eff_size.x * 0.5).clamp(min_x, max_x);

        let above_y = frame_rect.min.y - TOOLBAR_GAP_PT - eff_size.y;
        if above_y >= viewport_rect.min.y + 6.0 {
            return Self {
                slot: ToolbarSlot::AboveFrame,
                rect: egui::Rect::from_min_size(egui::pos2(x, above_y), eff_size),
                locked: false,
            };
        }

        let below_y = frame_rect.max.y + TOOLBAR_GAP_PT;
        if below_y + eff_size.y <= viewport_rect.max.y - 6.0 {
            return Self {
                slot: ToolbarSlot::BelowFrame,
                rect: egui::Rect::from_min_size(egui::pos2(x, below_y), eff_size),
                locked: false,
            };
        }

        let docked_y = viewport_rect.min.y + 8.0;
        Self {
            slot: ToolbarSlot::DockedTop,
            rect: egui::Rect::from_min_size(egui::pos2(x, docked_y), eff_size),
            locked: false,
        }
    }

    pub fn update_for_frame(
        &mut self,
        new_frame_rect: egui::Rect,
        viewport_rect: egui::Rect,
        is_typing_or_interacting: bool,
    ) {
        self.locked = is_typing_or_interacting;
        let size = self.rect.size();

        if is_typing_or_interacting {
            // Freeze toolbar position while typing or interacting with popovers!
            // Only move if the growing paragraph actually overlaps the toolbar beyond 28pt hysteresis.
            let overlap = self.rect.intersect(new_frame_rect);
            let overlap_depth = if overlap.is_positive() {
                overlap.height().min(overlap.width())
            } else {
                0.0
            };
            if overlap_depth <= TOOLBAR_HYSTERESIS_PT {
                return;
            }
        }

        let ideal = Self::compute_initial(new_frame_rect, viewport_rect, size);
        let delta = (ideal.rect.min - self.rect.min).length();
        let out_of_viewport = !viewport_rect.contains_rect(self.rect);
        if ideal.slot != self.slot || delta > TOOLBAR_HYSTERESIS_PT || out_of_viewport {
            self.slot = ideal.slot;
            self.rect = ideal.rect;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeHandleKind {
    NorthWest,
    North,
    NorthEast,
    East,
    SouthEast,
    South,
    SouthWest,
    West,
    MoveGrip,
}

impl ResizeHandleKind {
    pub fn cursor_icon(self) -> egui::CursorIcon {
        match self {
            Self::NorthWest | Self::SouthEast => egui::CursorIcon::ResizeNwSe,
            Self::NorthEast | Self::SouthWest => egui::CursorIcon::ResizeNeSw,
            Self::North | Self::South => egui::CursorIcon::ResizeVertical,
            Self::East | Self::West => egui::CursorIcon::ResizeHorizontal,
            Self::MoveGrip => egui::CursorIcon::Grab,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HandleVisualSpec {
    pub kind: ResizeHandleKind,
    pub visual_rect: egui::Rect,
    pub hit_rect: egui::Rect,
}

pub fn compute_adaptive_handles(
    frame_rect: egui::Rect,
    actively_typing: bool,
) -> Vec<HandleVisualSpec> {
    if actively_typing {
        return Vec::new();
    }

    let is_small = frame_rect.width() < 96.0 || frame_rect.height() < 34.0;
    let vis_size = egui::vec2(7.0, 7.0);
    let hit_size = egui::vec2(16.0, 16.0);

    let make = |kind: ResizeHandleKind, center: egui::Pos2| HandleVisualSpec {
        kind,
        visual_rect: egui::Rect::from_center_size(center, vis_size),
        hit_rect: egui::Rect::from_center_size(center, hit_size),
    };

    let mut handles = Vec::new();
    if is_small {
        // 4 external corner handles + 1 external move grip so handles never block inner text selection
        let ext = 4.0;
        handles.push(make(
            ResizeHandleKind::NorthWest,
            egui::pos2(frame_rect.min.x - ext, frame_rect.min.y - ext),
        ));
        handles.push(make(
            ResizeHandleKind::NorthEast,
            egui::pos2(frame_rect.max.x + ext, frame_rect.min.y - ext),
        ));
        handles.push(make(
            ResizeHandleKind::SouthEast,
            egui::pos2(frame_rect.max.x + ext, frame_rect.max.y + ext),
        ));
        handles.push(make(
            ResizeHandleKind::SouthWest,
            egui::pos2(frame_rect.min.x - ext, frame_rect.max.y + ext),
        ));
    } else {
        handles.push(make(ResizeHandleKind::NorthWest, frame_rect.left_top()));
        handles.push(make(ResizeHandleKind::North, frame_rect.center_top()));
        handles.push(make(ResizeHandleKind::NorthEast, frame_rect.right_top()));
        handles.push(make(ResizeHandleKind::East, frame_rect.right_center()));
        handles.push(make(ResizeHandleKind::SouthEast, frame_rect.right_bottom()));
        handles.push(make(ResizeHandleKind::South, frame_rect.center_bottom()));
        handles.push(make(ResizeHandleKind::SouthWest, frame_rect.left_bottom()));
        handles.push(make(ResizeHandleKind::West, frame_rect.left_center()));
    }

    let grip_center = egui::pos2(frame_rect.min.x - 14.0, frame_rect.center().y);
    handles.push(HandleVisualSpec {
        kind: ResizeHandleKind::MoveGrip,
        visual_rect: egui::Rect::from_center_size(grip_center, egui::vec2(10.0, 18.0)),
        hit_rect: egui::Rect::from_center_size(grip_center, egui::vec2(18.0, 22.0)),
    });

    handles
}

#[derive(Debug, Clone)]
pub enum ToolbarAction {
    SetFontFamily(String),
    StepFontSize(f64),
    ToggleBold,
    ToggleItalic,
    SetColor(ColorRgba),
    SetAlignment(TextAlignment),
    UpdateScanParams(ScanRepairParams),
    TriggerAiFontSynthesis,
    OpenAiFontSettings,
    EraseScanBackgroundOnly,
    DeleteBlock,
    CommitBlock,
    ExpandFrameToFitOverflow,
    ShrinkFontToFitOverflow,
}

pub struct ToolbarRenderProps<'a> {
    pub engine: BlockEngineKind,
    pub font_match: Option<&'a FontMatchResult>,
    pub available_families: &'a [(String, String, bool)],
    pub current_family: &'a str,
    pub font_size_pt: f64,
    pub bold: bool,
    pub italic: bool,
    pub color: ColorRgba,
    pub alignment: TextAlignment,
    pub scan_params: ScanRepairParams,
    pub has_synthesized_patch: bool,
    pub ai_provider_badge: &'a str,
    pub ai_synth_inflight: bool,
    pub ocr_confidence: Option<f32>,
    pub tokens: ThemeTokens,
}

pub fn render_floating_toolbar(
    ctx: &egui::Context,
    anchor: &FloatingToolbarAnchor,
    props: &ToolbarRenderProps<'_>,
) -> (Vec<ToolbarAction>, bool) {
    let mut actions = Vec::new();
    let mut interacting = false;

    let frame = egui::Frame::NONE
        .fill(props.tokens.surface_elevated)
        .stroke(egui::Stroke::new(1.0, props.tokens.hairline_border))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .shadow(egui::Shadow {
            offset: [0, 4],
            blur: 14,
            spread: 0,
            color: egui::Color32::from_black_alpha(if props.tokens.is_dark { 110 } else { 36 }),
        });

    egui::Area::new(egui::Id::unique("pdf_floating_context_toolbar"))
        .fixed_pos(anchor.rect.min)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_max_width((anchor.rect.width() - 20.0).max(120.0));
                egui::ScrollArea::horizontal()
                    .id_salt("floating_tb_horiz_scroll")
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    if props.engine == BlockEngineKind::ScannedImage {
                        let badge = egui::RichText::new("扫描文字")
                            .size(12.0)
                            .strong()
                            .color(props.tokens.scan_accent);
                        ui.label(badge).on_hover_text("当前编辑区域来自扫描件离线 OCR 与背景修复引擎");
                        ui.separator();
                    }

                    // Font selector with confidence status disclosure
                    let font_badge = match props.font_match {
                        Some(m) if m.quality == FontMatchQuality::ExactMatch => {
                            format!("{} · 已匹配", m.display_label)
                        }
                        Some(m) => format!("近似：{}", m.display_label),
                        None => props.current_family.to_string(),
                    };

                    let combo_resp = egui::ComboBox::from_id_salt("floating_tb_font_combo")
                        .selected_text(egui::RichText::new(font_badge).size(13.0))
                        .width(138.0)
                        .show_ui(ui, |ui| {
                            interacting = true;
                            for (fam, display, is_cjk) in props.available_families {
                                let tag = if *is_cjk {
                                    format!("{display} ({fam})")
                                } else {
                                    display.clone()
                                };
                                if ui
                                    .selectable_label(fam == props.current_family, tag)
                                    .clicked()
                                {
                                    actions.push(ToolbarAction::SetFontFamily(fam.clone()));
                                }
                            }
                        });
                    if combo_resp.response.hovered() || combo_resp.response.has_focus() {
                        interacting = true;
                    }

                    ui.separator();

                    // Font size stepper
                    if ui
                        .button("−")
                        .on_hover_text("减小字号 (0.5 pt)")
                        .clicked()
                    {
                        interacting = true;
                        actions.push(ToolbarAction::StepFontSize(-0.5));
                    }
                    ui.label(
                        egui::RichText::new(format!("{:.1}", props.font_size_pt))
                            .size(13.0)
                            .strong(),
                    )
                    .on_hover_text("当前字号 (pt)");
                    if ui
                        .button("+")
                        .on_hover_text("增大字号 (0.5 pt)")
                        .clicked()
                    {
                        interacting = true;
                        actions.push(ToolbarAction::StepFontSize(0.5));
                    }

                    ui.separator();

                    // Bold / Italic
                    if ui
                        .selectable_label(props.bold, egui::RichText::new("B").strong())
                        .on_hover_text("加粗")
                        .clicked()
                    {
                        interacting = true;
                        actions.push(ToolbarAction::ToggleBold);
                    }
                    if ui
                        .selectable_label(props.italic, egui::RichText::new("I").italics())
                        .on_hover_text("斜体")
                        .clicked()
                    {
                        interacting = true;
                        actions.push(ToolbarAction::ToggleItalic);
                    }

                    // Quick ink color swatches
                    let presets = [
                        ("标准黑", ColorRgba::rgb(20, 22, 26)),
                        ("深海蓝", ColorRgba::rgb(25, 75, 175)),
                        ("批注红", ColorRgba::rgb(195, 35, 35)),
                    ];
                    for (name, c) in presets {
                        let c32 = egui::Color32::from_rgb(c.r, c.g, c.b);
                        let (rect, resp) =
                            ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
                        ui.painter().circle_filled(rect.center(), 7.0, c32);
                        if props.color.r.abs_diff(c.r) < 25
                            && props.color.g.abs_diff(c.g) < 25
                            && props.color.b.abs_diff(c.b) < 25
                        {
                            ui.painter().circle_stroke(
                                rect.center(),
                                8.5,
                                egui::Stroke::new(1.5, props.tokens.vector_accent),
                            );
                        }
                        if resp.on_hover_text(format!("文字颜色：{name}")).clicked() {
                            interacting = true;
                            actions.push(ToolbarAction::SetColor(c));
                        }
                    }

                    ui.separator();

                    // Alignment toggle
                    for (align, lbl, tip) in [
                        (TextAlignment::Left, "左", "左对齐"),
                        (TextAlignment::Center, "中", "居中对齐"),
                        (TextAlignment::Right, "右", "右对齐"),
                    ] {
                        if ui
                            .selectable_label(props.alignment == align, lbl)
                            .on_hover_text(tip)
                            .clicked()
                        {
                            interacting = true;
                            actions.push(ToolbarAction::SetAlignment(align));
                        }
                    }

                    if props.engine == BlockEngineKind::ScannedImage {
                        ui.separator();
                        ui.menu_button("墨迹融合 ▾", |ui| {
                            interacting = true;
                            let mut p = props.scan_params;
                            ui.label(egui::RichText::new("扫描件字体质感与背景修复").strong());
                            let r0 = ui
                                .checkbox(
                                    &mut p.prefer_same_page_glyphs,
                                    "同页真字拼贴（优先复用本页原图数字/字符像素）",
                                )
                                .on_hover_text("适合修改日期、编号、金额：优先从本页原扫描图提取真实字符像素拼贴，缺失字符自动回退匹配字体");
                            let r1 = ui.add(
                                egui::Slider::new(&mut p.scan_realism, 0.0..=1.0).text("扫描模糊融合度"),
                            );
                            let r_w = ui.add(
                                egui::Slider::new(&mut p.stroke_weight_delta, -0.45..=0.90)
                                    .text("笔画粗细微调"),
                            );
                            let r_h = ui.add(
                                egui::Slider::new(&mut p.horiz_scale_pct, 82.0..=120.0)
                                    .text("字宽比例 (%)"),
                            );
                            let mut dil = p.mask_dilation_px as u32;
                            let r2 = ui.add(egui::Slider::new(&mut dil, 1..=6).text("背景掩膜扩展"));
                            p.mask_dilation_px = dil as u8;
                            let r3 = ui.checkbox(&mut p.protect_lines, "保护穿过文字的表格线");
                            ui.separator();
                            if ui
                                .button(format!("配置 AI 字体接口（当前：{}）…", props.ai_provider_badge))
                                .clicked()
                            {
                                ui.close();
                                actions.push(ToolbarAction::OpenAiFontSettings);
                            }
                            if r0.changed()
                                || r1.changed()
                                || r_w.changed()
                                || r_h.changed()
                                || r2.changed()
                                || r3.changed()
                            {
                                actions.push(ToolbarAction::UpdateScanParams(p));
                            }
                        });

                        let ai_lbl = if props.ai_synth_inflight {
                            "⟳ AI 复现中…"
                        } else if props.has_synthesized_patch {
                            "✨ AI 已精绘"
                        } else {
                            "✨ AI 复现字体"
                        };
                        let ai_col = if props.has_synthesized_patch {
                            props.tokens.scan_accent
                        } else {
                            props.tokens.accent_text
                        };
                        if ui
                            .add_enabled(
                                !props.ai_synth_inflight,
                                egui::Button::new(egui::RichText::new(ai_lbl).color(ai_col).strong()),
                            )
                            .on_hover_text(format!(
                                "调用本地模型或外部 API（{}）按原扫描截图笔锋 1:1 复现当前修改文字；若未配置将打开接口设置",
                                props.ai_provider_badge
                            ))
                            .clicked()
                        {
                            interacting = true;
                            actions.push(ToolbarAction::TriggerAiFontSynthesis);
                        }

                        if ui
                            .button("智能擦除")
                            .on_hover_text("视觉修复底纹纸纹并覆盖擦除原区域文字（用于版面清理，不替代机密信息的底层永久脱敏）")
                            .clicked()
                        {
                            interacting = true;
                            actions.push(ToolbarAction::EraseScanBackgroundOnly);
                        }
                    }

                    ui.separator();
                    if ui
                        .button("删除")
                        .on_hover_text("删除此段落块")
                        .clicked()
                    {
                        interacting = true;
                        actions.push(ToolbarAction::DeleteBlock);
                    }
                    if ui
                        .button(
                            egui::RichText::new("完成")
                                .color(props.tokens.vector_accent)
                                .strong(),
                        )
                        .on_hover_text("确认当前段落修改 (Ctrl+Enter)")
                        .clicked()
                    {
                        interacting = true;
                        actions.push(ToolbarAction::CommitBlock);
                    }
                        });
                    });

                if let Some(conf) = props.ocr_confidence {
                    if conf < 0.82 {
                        ui.add_space(3.0);
                        ui.label(
                            egui::RichText::new("⚠ 部分文字识别结果可能不准确，请核对")
                                .size(12.0)
                                .color(props.tokens.scan_accent),
                        );
                    }
                }
            });
        });

    (actions, interacting)
}

pub fn render_overflow_action_bar(
    ctx: &egui::Context,
    frame_screen_rect: egui::Rect,
    viewport_rect: egui::Rect,
    overflow: OverflowInfo,
    has_collision_below: bool,
    tokens: ThemeTokens,
) -> Option<ToolbarAction> {
    let mut chosen = None;
    let est_w = 460.0f32.min((viewport_rect.width() - 16.0).max(160.0));
    let est_h = 38.0f32;
    let x = frame_screen_rect
        .min
        .x
        .clamp(viewport_rect.min.x + 8.0, (viewport_rect.max.x - est_w - 8.0).max(viewport_rect.min.x + 8.0));
    let below_y = frame_screen_rect.max.y + 6.0;
    let y = if below_y + est_h <= viewport_rect.max.y - 6.0 {
        below_y
    } else {
        (frame_screen_rect.min.y - est_h - 6.0).max(viewport_rect.min.y + 8.0)
    };
    let pos = egui::pos2(x, y);
    let card = egui::Frame::NONE
        .fill(tokens.surface_elevated)
        .stroke(egui::Stroke::new(1.2, tokens.scan_accent))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 5));

    egui::Area::new(egui::Id::unique("pdf_overflow_action_bar"))
        .fixed_pos(pos)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            card.show(ui, |ui| {
                ui.horizontal(|ui| {
                    let msg = if has_collision_below {
                        format!(
                            "⚠ 超出 {} 行（下方紧邻其他内容，建议缩小字号或手动调整位置）",
                            overflow.hidden_line_count
                        )
                    } else {
                        format!("⚠ 文字超出当前文本框（隐藏 {} 行）", overflow.hidden_line_count)
                    };
                    ui.label(
                        egui::RichText::new(msg)
                            .size(12.5)
                            .color(tokens.scan_accent),
                    );
                    if ui
                        .button("自动扩展文本框")
                        .on_hover_text("向下扩展段落边框高度以完整显示全部换行文字")
                        .clicked()
                    {
                        chosen = Some(ToolbarAction::ExpandFrameToFitOverflow);
                    }
                    if ui
                        .button("缩小字号以适应")
                        .on_hover_text("在保持框大小不变的前提下自动微调字号以容纳全部文字")
                        .clicked()
                    {
                        chosen = Some(ToolbarAction::ShrinkFontToFitOverflow);
                    }
                });
            });
        });
    chosen
}
