use super::transform::Affine2D;

/// Raw PDF user-space coordinate (bottom-left origin prior to CropBox/Rotate/UserUnit).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdfPoint {
    pub x: f64,
    pub y: f64,
}

impl PdfPoint {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Normalized top-left-origin page coordinate in PDF points (1/72 inch * UserUnit),
/// after applying `/CropBox` (or `/MediaBox`) clipping origin and `/Rotate`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PagePoint {
    pub x: f64,
    pub y: f64,
}

impl PagePoint {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Logical UI coordinate in window points (`egui::Pos2` space, pre-HiDPI scale).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenPoint {
    pub x: f64,
    pub y: f64,
}

impl ScreenPoint {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Physical framebuffer pixel coordinate (`ScreenPoint * pixels_per_point`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhysicalPixel {
    pub x: f64,
    pub y: f64,
}

impl PhysicalPixel {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectPt {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl RectPt {
    pub fn new(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self {
            x0: x0.min(x1),
            y0: y0.min(y1),
            x1: x0.max(x1),
            y1: y0.max(y1),
        }
    }

    pub fn width(&self) -> f64 {
        (self.x1 - self.x0).max(0.0)
    }

    pub fn height(&self) -> f64 {
        (self.y1 - self.y0).max(0.0)
    }

    pub fn contains(&self, p: PagePoint) -> bool {
        p.x >= self.x0 && p.x <= self.x1 && p.y >= self.y0 && p.y <= self.y1
    }

    pub fn intersects(&self, other: &RectPt) -> bool {
        self.x0 < other.x1 && self.x1 > other.x0 && self.y0 < other.y1 && self.y1 > other.y0
    }

    pub fn intersection(&self, other: &RectPt) -> Option<RectPt> {
        let x0 = self.x0.max(other.x0);
        let y0 = self.y0.max(other.y0);
        let x1 = self.x1.min(other.x1);
        let y1 = self.y1.min(other.y1);
        if x1 > x0 && y1 > y0 {
            Some(RectPt { x0, y0, x1, y1 })
        } else {
            None
        }
    }

    pub fn union(&self, other: &RectPt) -> RectPt {
        RectPt::new(
            self.x0.min(other.x0),
            self.y0.min(other.y0),
            self.x1.max(other.x1),
            self.y1.max(other.y1),
        )
    }

    pub fn expand(&self, pad: f64) -> RectPt {
        RectPt::new(self.x0 - pad, self.y0 - pad, self.x1 + pad, self.y1 + pad)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadPt {
    pub points: [PagePoint; 4],
}

impl QuadPt {
    pub fn from_rect(rect: RectPt, transform: Affine2D) -> Self {
        let corners = [
            (rect.x0, rect.y0),
            (rect.x1, rect.y0),
            (rect.x1, rect.y1),
            (rect.x0, rect.y1),
        ];
        let mut pts = [PagePoint::new(0.0, 0.0); 4];
        for (i, (x, y)) in corners.into_iter().enumerate() {
            let (tx, ty) = transform.apply(x, y);
            pts[i] = PagePoint::new(tx, ty);
        }
        Self { points: pts }
    }

    pub fn bounding_rect(&self) -> RectPt {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for p in &self.points {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        RectPt::new(min_x, min_y, max_x, max_y)
    }

    pub fn contains_point(&self, p: PagePoint) -> bool {
        let mut sign: Option<bool> = None;
        for i in 0..4 {
            let a = self.points[i];
            let b = self.points[(i + 1) % 4];
            let cross = (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
            if cross.abs() > 1e-9 {
                let pos = cross > 0.0;
                if let Some(s) = sign {
                    if s != pos {
                        return false;
                    }
                } else {
                    sign = Some(pos);
                }
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParagraphGeometry {
    pub local_bounds: RectPt,
    pub local_to_page: Affine2D,
}

impl ParagraphGeometry {
    pub fn from_page_rect(rect: RectPt) -> Self {
        Self {
            local_bounds: RectPt::new(0.0, 0.0, rect.width(), rect.height()),
            local_to_page: Affine2D::translate(rect.x0, rect.y0),
        }
    }

    pub fn page_quad(&self) -> QuadPt {
        QuadPt::from_rect(self.local_bounds, self.local_to_page)
    }

    pub fn page_bounds(&self) -> RectPt {
        self.page_quad().bounding_rect()
    }
}
