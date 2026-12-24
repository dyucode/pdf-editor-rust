#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use pdf_desktop::app::PdfEditorApp;

fn build_app_icon() -> Arc<egui::IconData> {
    let w = 32usize;
    let h = 32usize;
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            let in_card = (4..28).contains(&x) && (2..30).contains(&y);
            if !in_card {
                continue;
            }
            // Rounded blue card + crisp white text lines
            let is_line = ((9..23).contains(&x) && (10..12).contains(&y))
                || ((9..23).contains(&x) && (15..17).contains(&y))
                || ((9..19).contains(&x) && (20..22).contains(&y));
            if is_line {
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 255;
            } else {
                rgba[idx] = 0x25;
                rgba[idx + 1] = 0x63;
                rgba[idx + 2] = 0xEB;
                rgba[idx + 3] = 255;
            }
        }
    }
    Arc::new(egui::IconData {
        rgba,
        width: w as u32,
        height: h as u32,
    })
}

fn main() -> eframe::Result {
    let startup_path = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .filter(|p| p.exists());

    let viewport = egui::ViewportBuilder::default()
        .with_title("PDF 编辑器")
        .with_inner_size([1360.0, 900.0])
        .with_min_inner_size([900.0, 620.0])
        .with_drag_and_drop(true)
        .with_icon(build_app_icon());

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "pdf-editor",
        options,
        Box::new(move |cc| Ok(Box::new(PdfEditorApp::new(cc, startup_path)))),
    )
}
