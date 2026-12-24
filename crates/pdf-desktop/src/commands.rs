use eframe::egui;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTool {
    /// Default unified select + direct caret text editing (`编辑`).
    Edit,
    /// Marquee region OCR & background repair (`框选修复`).
    RegionRepair,
    /// Explicit viewport pan (`抓手`).
    HandPan,
}

impl ActiveTool {
    pub fn label(self) -> &'static str {
        match self {
            Self::Edit => "编辑",
            Self::RegionRepair => "框选修复",
            Self::HandPan => "抓手",
        }
    }

    pub fn tooltip(self) -> &'static str {
        match self {
            Self::Edit => "编辑文字与段落：单击文字直接输入，拖动边框移动或调整宽度",
            Self::RegionRepair => "框选修复：在扫描件或页面上拖拽框选区域，进行离线文字识别或智能擦除",
            Self::HandPan => "抓手平移：拖动页面视图（非输入状态下也可按住空格键或鼠标中键平移）",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppShortcut {
    OpenFile,
    Save,
    SaveAs,
    Undo,
    Redo,
    ActualSizeZoom,
    CommitEdit,
    CancelOrEscape,
    CompareOriginalHold(bool),
}

/// Evaluates global application shortcuts while strictly isolating single-letter shortcuts
/// and intra-editor Undo/Redo during active editing or IME composition.
pub fn poll_global_shortcuts(
    input: &egui::InputState,
    is_editing: bool,
    is_composing: bool,
) -> Vec<AppShortcut> {
    let mut out = Vec::new();
    let cmd = input.modifiers.command || input.modifiers.ctrl;

    if cmd && input.key_pressed(egui::Key::O) {
        out.push(AppShortcut::OpenFile);
    }
    if cmd && input.modifiers.shift && input.key_pressed(egui::Key::S) {
        out.push(AppShortcut::SaveAs);
    } else if cmd && input.key_pressed(egui::Key::S) {
        out.push(AppShortcut::Save);
    }
    if cmd && input.key_pressed(egui::Key::Num0) {
        out.push(AppShortcut::ActualSizeZoom);
    }

    // Document-level Undo/Redo & Compare Original are isolated while editing/composing
    if !is_editing && !is_composing {
        if cmd && input.modifiers.shift && input.key_pressed(egui::Key::Z) {
            out.push(AppShortcut::Redo);
        } else if cmd && input.key_pressed(egui::Key::Y) {
            out.push(AppShortcut::Redo);
        } else if cmd && input.key_pressed(egui::Key::Z) {
            out.push(AppShortcut::Undo);
        }

        if input.modifiers.alt && input.key_pressed(egui::Key::Backslash) {
            out.push(AppShortcut::CompareOriginalHold(true));
        }
        if input.key_released(egui::Key::Backslash) {
            out.push(AppShortcut::CompareOriginalHold(false));
        }
    }

    out
}
