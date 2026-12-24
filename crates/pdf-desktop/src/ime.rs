use std::ops::Range;

use eframe::egui;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImeCompositionState {
    pub preedit: String,
    pub active_range_chars: Option<Range<usize>>,
    pub interrupt_next_frame: bool,
}

impl ImeCompositionState {
    pub fn is_composing(&self) -> bool {
        !self.preedit.is_empty()
    }

    pub fn clear(&mut self) {
        self.preedit.clear();
        self.active_range_chars = None;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyFilterDecision {
    /// Key belongs exclusively to OS IME candidate window; ignore in editor & global shortcuts.
    ConsumedByIme,
    /// Cancel active IME preedit only (do NOT cancel paragraph draft!).
    CancelImePreeditOnly,
    /// Pass through to normal paragraph editor / command handler.
    ForwardToEditor,
}

pub fn classify_key_during_editing(
    ime: &ImeCompositionState,
    key: egui::Key,
    modifiers: egui::Modifiers,
) -> KeyFilterDecision {
    if !ime.is_composing() {
        return KeyFilterDecision::ForwardToEditor;
    }

    let has_cmd = modifiers.command || modifiers.ctrl;
    match key {
        egui::Key::Escape => KeyFilterDecision::CancelImePreeditOnly,
        egui::Key::Enter if !has_cmd => KeyFilterDecision::ConsumedByIme,
        egui::Key::Space
        | egui::Key::Backspace
        | egui::Key::Delete
        | egui::Key::Tab
        | egui::Key::ArrowLeft
        | egui::Key::ArrowRight
        | egui::Key::ArrowUp
        | egui::Key::ArrowDown
        | egui::Key::PageUp
        | egui::Key::PageDown => KeyFilterDecision::ConsumedByIme,
        egui::Key::Num1
        | egui::Key::Num2
        | egui::Key::Num3
        | egui::Key::Num4
        | egui::Key::Num5
        | egui::Key::Num6
        | egui::Key::Num7
        | egui::Key::Num8
        | egui::Key::Num9
            if !has_cmd =>
        {
            KeyFilterDecision::ConsumedByIme
        }
        _ => KeyFilterDecision::ForwardToEditor,
    }
}

pub fn build_egui_ime_output(
    frame_screen_rect: egui::Rect,
    caret_screen_rect: egui::Rect,
    interrupt: bool,
) -> egui::output::IMEOutput {
    egui::output::IMEOutput {
        purpose: egui::IMEPurpose::Normal,
        rect: frame_screen_rect,
        cursor_rect: caret_screen_rect,
        should_interrupt_composition: interrupt,
    }
}
