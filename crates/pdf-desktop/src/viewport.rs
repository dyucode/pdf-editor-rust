use eframe::egui;
use pdf_core::geometry::{PageBoxSpec, PagePoint, PageViewportTransform, RectPt, ScreenPoint};

#[derive(Debug, Clone, Copy)]
pub struct ViewportState {
    pub zoom: f64,
    pub pan_offset: egui::Vec2,
    pub comparing_original: bool,
    pub needs_initial_fit: bool,
}

impl Default for ViewportState {
    fn default() -> Self {
        Self {
            zoom: 1.25,
            pan_offset: egui::Vec2::new(48.0, 56.0),
            comparing_original: false,
            needs_initial_fit: true,
        }
    }
}

impl ViewportState {
    pub fn display_dimensions_pt(spec: PageBoxSpec) -> (f64, f64) {
        PageViewportTransform {
            spec,
            page_origin_screen: ScreenPoint::new(0.0, 0.0),
            zoom: 1.0,
            pixels_per_point: 1.0,
        }
        .page_dimensions_pt()
    }

    pub fn zoom_around_screen_point(&mut self, factor: f64, anchor_in_canvas: egui::Pos2) {
        let old_z = self.zoom.max(0.02);
        let new_z = (old_z * factor).clamp(0.05, 4.0);
        let ratio = (new_z / old_z) as f32;
        let rel = anchor_in_canvas.to_vec2() - self.pan_offset;
        self.pan_offset = anchor_in_canvas.to_vec2() - rel * ratio;
        self.zoom = new_z;
    }

    pub fn set_zoom_around_center(
        &mut self,
        new_zoom: f64,
        canvas_size: egui::Vec2,
        page_w_pt: f64,
        page_h_pt: f64,
    ) {
        let target = new_zoom.clamp(0.05, 4.0);
        let factor = target / self.zoom.max(0.02);
        let center = egui::pos2(canvas_size.x * 0.5, canvas_size.y * 0.5);
        self.zoom_around_screen_point(factor, center);
        self.needs_initial_fit = false;
        self.clamp_pan(canvas_size, page_w_pt, page_h_pt);
    }

    /// Fits the entire page comfortably inside `canvas_size` (leaving top clearance for the floating
    /// tool capsule) and centers it horizontally.
    pub fn fit_page_in_canvas(
        &mut self,
        canvas_size: egui::Vec2,
        page_w_pt: f64,
        page_h_pt: f64,
    ) {
        let top_pad = 58.0f32;
        let bottom_pad = 24.0f32;
        let side_pad = 48.0f32;
        let usable_w = (canvas_size.x - side_pad * 2.0).max(200.0) as f64;
        let usable_h = (canvas_size.y - top_pad - bottom_pad).max(200.0) as f64;
        let zx = usable_w / page_w_pt.max(1.0);
        let zy = usable_h / page_h_pt.max(1.0);
        // U5: Allow down to 5% zoom so oversized architectural sheets fit completely in window!
        self.zoom = zx.min(zy).clamp(0.05, 2.20);
        let rendered_w = (page_w_pt * self.zoom) as f32;
        let rendered_h = (page_h_pt * self.zoom) as f32;
        let cx = ((canvas_size.x - rendered_w) * 0.5).max(20.0);
        let cy = (top_pad + ((canvas_size.y - top_pad - bottom_pad - rendered_h) * 0.5).max(0.0))
            .max(top_pad);
        self.pan_offset = egui::vec2(cx, cy);
        self.needs_initial_fit = false;
    }

    pub fn fit_page_width(&mut self, canvas_size: egui::Vec2, page_width_pt: f64) {
        let usable_w = (canvas_size.x - 88.0).max(200.0) as f64;
        self.zoom = (usable_w / page_width_pt.max(1.0)).clamp(0.05, 3.0);
        let rendered_w = (page_width_pt * self.zoom) as f32;
        self.pan_offset = egui::vec2(((canvas_size.x - rendered_w) * 0.5).max(20.0), 58.0);
        self.needs_initial_fit = false;
    }

    /// Ensures the document can be freely panned across the canvas without ever getting stranded
    /// off-screen or clipped behind the left thumbnail rail when zooming out.
    pub fn clamp_pan(&mut self, canvas_size: egui::Vec2, page_w_pt: f64, page_h_pt: f64) {
        if canvas_size.x < 64.0 || canvas_size.y < 64.0 {
            return;
        }
        let pw = (page_w_pt * self.zoom) as f32;
        let ph = (page_h_pt * self.zoom) as f32;

        if pw + 40.0 <= canvas_size.x {
            let min_x = 20.0;
            let max_x = (canvas_size.x - pw - 20.0).max(min_x);
            self.pan_offset.x = self.pan_offset.x.clamp(min_x, max_x);
        } else {
            let min_x = canvas_size.x - pw - 72.0;
            let max_x = 72.0;
            self.pan_offset.x = self.pan_offset.x.clamp(min_x, max_x);
        }

        if ph + 76.0 <= canvas_size.y {
            let min_y = 20.0;
            let max_y = (canvas_size.y - ph - 20.0).max(min_y);
            self.pan_offset.y = self.pan_offset.y.clamp(min_y, max_y);
        } else {
            let min_y = canvas_size.y - ph - 72.0;
            let max_y = 72.0;
            self.pan_offset.y = self.pan_offset.y.clamp(min_y, max_y);
        }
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
