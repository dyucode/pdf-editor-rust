use eframe::egui;
use pdf_core::geometry::{PageBoxSpec, PagePoint, PageViewportTransform, RectPt, ScreenPoint};

#[derive(Debug, Clone, Copy)]
pub struct ViewportState {
    pub zoom: f64,
    pub pan_offset: egui::Vec2,
    pub comparing_original: bool,
}

impl Default for ViewportState {
    fn default() -> Self {
        Self {
            zoom: 1.25,
            pan_offset: egui::Vec2::new(36.0, 28.0),
            comparing_original: false,
        }
    }
}

impl ViewportState {
    pub fn zoom_around_screen_point(&mut self, factor: f64, anchor_in_canvas: egui::Pos2) {
        let old_z = self.zoom;
        let new_z = (old_z * factor).clamp(0.35, 4.0);
        let ratio = (new_z / old_z) as f32;
        let rel = anchor_in_canvas.to_vec2() - self.pan_offset;
        self.pan_offset = anchor_in_canvas.to_vec2() - rel * ratio;
        self.zoom = new_z;
    }

    pub fn fit_page_width(&mut self, canvas_size: egui::Vec2, page_width_pt: f64) {
        let usable_w = (canvas_size.x - 64.0).max(200.0) as f64;
        self.zoom = (usable_w / page_width_pt.max(1.0)).clamp(0.35, 3.0);
        let rendered_w = (page_width_pt * self.zoom) as f32;
        self.pan_offset = egui::vec2(((canvas_size.x - rendered_w) * 0.5).max(16.0), 24.0);
    }

    pub fn build_page_transform(
        &self,
        canvas_min: egui::Pos2,
        box_spec: PageBoxSpec,
        pixels_per_point: f32,
    ) -> PageViewportTransform {
        PageViewportTransform {
            spec: box_spec,
            page_origin_screen: ScreenPoint::new(
                (canvas_min.x + self.pan_offset.x) as f64,
                (canvas_min.y + self.pan_offset.y) as f64,
            ),
            zoom: self.zoom,
            pixels_per_point: pixels_per_point as f64,
        }
    }

    pub fn page_rect_to_screen(xform: &PageViewportTransform, r: RectPt) -> egui::Rect {
        let tl = xform.page_to_screen(PagePoint::new(r.x0, r.y0));
        let br = xform.page_to_screen(PagePoint::new(r.x1, r.y1));
        egui::Rect::from_min_max(
            egui::pos2(tl.x as f32, tl.y as f32),
            egui::pos2(br.x as f32, br.y as f32),
        )
    }

    pub fn screen_pos_to_page(xform: &PageViewportTransform, pos: egui::Pos2) -> PagePoint {
        xform.screen_to_page(ScreenPoint::new(pos.x as f64, pos.y as f64))
    }
}
