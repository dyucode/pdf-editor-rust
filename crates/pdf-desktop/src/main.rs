#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use pdf_desktop::app::PdfEditorApp;

fn build_app_icon() -> Arc<egui::IconData> {
    let w = 64usize;
    let h = 64usize;
    let mut rgba = vec![0u8; w * h * 4];
    let sdf_round_box = |px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32| -> f32 {
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let hx = 0.5 * (x1 - x0) - r;
        let hy = 0.5 * (y1 - y0) - r;
        let dx = (px - cx).abs() - hx;
        let dy = (py - cy).abs() - hy;
        let out = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
        out + dx.max(dy).min(0.0) - r
    };

    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let idx = (y * w + x) * 4;

            let d_card = sdf_round_box(fx, fy, 9.0, 5.0, 53.0, 59.0, 9.0);
            let card_alpha = (0.5 - d_card).clamp(0.0, 1.0);
            if card_alpha > 0.0 {
                let t = (fy / h as f32).clamp(0.0, 1.0);
                let mut r = (0x3B as f32 * (1.0 - t) + 0x1D as f32 * t).round();
                let mut g = (0x82 as f32 * (1.0 - t) + 0x4E as f32 * t).round();
                let mut b = (0xF6 as f32 * (1.0 - t) + 0xD8 as f32 * t).round();

                // White paragraph lines
                let d_l1 = sdf_round_box(fx, fy, 17.0, 19.0, 45.0, 23.5, 2.0);
                let d_l2 = sdf_round_box(fx, fy, 17.0, 29.0, 45.0, 33.5, 2.0);
                let d_l3 = sdf_round_box(fx, fy, 17.0, 39.0, 35.0, 43.5, 2.0);
                let line_a = (0.5 - d_l1.min(d_l2).min(d_l3)).clamp(0.0, 1.0);
                r = r * (1.0 - line_a) + 255.0 * line_a;
                g = g * (1.0 - line_a) + 255.0 * line_a;
                b = b * (1.0 - line_a) + 255.0 * line_a;

                rgba[idx] = r as u8;
                rgba[idx + 1] = g as u8;
                rgba[idx + 2] = b as u8;
                rgba[idx + 3] = (card_alpha * 255.0).round() as u8;
            }

            // Amber edit badge at bottom-right
            let d_badge = ((fx - 47.5).powi(2) + (fy - 48.5).powi(2)).sqrt() - 10.5;
            let badge_a = (0.5 - d_badge).clamp(0.0, 1.0);
            if badge_a > 0.0 {
                let d_pen = sdf_round_box(fx, fy, 43.5, 46.8, 51.5, 50.2, 1.4);
                let pen_a = (0.5 - d_pen).clamp(0.0, 1.0);
                let br = 0xF5 as f32 * (1.0 - pen_a) + 255.0 * pen_a;
                let bg = 0x9E as f32 * (1.0 - pen_a) + 255.0 * pen_a;
                let bb = 0x0B as f32 * (1.0 - pen_a) + 255.0 * pen_a;
                let dst_a = rgba[idx + 3] as f32 / 255.0;
                let out_a = badge_a + dst_a * (1.0 - badge_a);
                if out_a > 0.0 {
                    rgba[idx] = ((br * badge_a + rgba[idx] as f32 * dst_a * (1.0 - badge_a)) / out_a).round() as u8;
                    rgba[idx + 1] = ((bg * badge_a + rgba[idx + 1] as f32 * dst_a * (1.0 - badge_a)) / out_a).round() as u8;
                    rgba[idx + 2] = ((bb * badge_a + rgba[idx + 2] as f32 * dst_a * (1.0 - badge_a)) / out_a).round() as u8;
                    rgba[idx + 3] = (out_a * 255.0).round() as u8;
                }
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
