use super::coordinates::{PagePoint, PdfPoint, PhysicalPixel, RectPt, ScreenPoint};

/// 2D affine matrix `[a, b, c, d, e, f]` mapping `(x, y) -> (a*x + c*y + e, b*x + d*y + f)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Affine2D {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Affine2D {
    pub const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    pub const fn new(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Self {
        Self { a, b, c, d, e, f }
    }

    pub const fn translate(tx: f64, ty: f64) -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, tx, ty)
    }

    pub const fn scale(sx: f64, sy: f64) -> Self {
        Self::new(sx, 0.0, 0.0, sy, 0.0, 0.0)
    }

    pub fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// Composes `self` followed by `next`: `next(self(p))`.
    pub fn then(&self, next: Affine2D) -> Affine2D {
        Affine2D {
            a: next.a * self.a + next.c * self.b,
            b: next.b * self.a + next.d * self.b,
            c: next.a * self.c + next.c * self.d,
            d: next.b * self.c + next.d * self.d,
            e: next.a * self.e + next.c * self.f + next.e,
            f: next.b * self.e + next.d * self.f + next.f,
        }
    }

    pub fn inverse(&self) -> Option<Affine2D> {
        let det = self.a * self.d - self.b * self.c;
        if det.abs() <= 1e-12 {
            return None;
        }
        let inv_det = 1.0 / det;
        let a = self.d * inv_det;
        let b = -self.b * inv_det;
        let c = -self.c * inv_det;
        let d = self.a * inv_det;
        let e = -(a * self.e + c * self.f);
        let f = -(b * self.e + d * self.f);
        Some(Affine2D { a, b, c, d, e, f })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageRotation {
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl PageRotation {
    pub fn from_degrees(deg: i32) -> Self {
        match deg.rem_euclid(360) {
            90 => Self::Deg90,
            180 => Self::Deg180,
            270 => Self::Deg270,
            _ => Self::Deg0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageBoxSpec {
    pub media_box: RectPt,
    pub crop_box: Option<RectPt>,
    pub rotation: PageRotation,
    pub user_unit: f64,
}

impl PageBoxSpec {
    pub fn effective_box(&self) -> RectPt {
        match self.crop_box {
            Some(cb) => RectPt::new(
                cb.x0.max(self.media_box.x0),
                cb.y0.max(self.media_box.y0),
                cb.x1.min(self.media_box.x1),
                cb.y1.min(self.media_box.y1),
            ),
            None => self.media_box,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageViewportTransform {
    pub spec: PageBoxSpec,
    pub page_origin_screen: ScreenPoint,
    pub zoom: f64,
    pub pixels_per_point: f64,
}

impl PageViewportTransform {
    pub fn page_dimensions_pt(&self) -> (f64, f64) {
        let eb = self.spec.effective_box();
        let u = self.spec.user_unit.max(1e-6);
        let w = eb.width() * u;
        let h = eb.height() * u;
        match self.spec.rotation {
            PageRotation::Deg0 | PageRotation::Deg180 => (w, h),
            PageRotation::Deg90 | PageRotation::Deg270 => (h, w),
        }
    }

    pub fn pdf_to_page_matrix(&self) -> Affine2D {
        let eb = self.spec.effective_box();
        let u = self.spec.user_unit.max(1e-6);
        match self.spec.rotation {
            // px = (x - x0)*u, py = (y1 - y)*u
            PageRotation::Deg0 => Affine2D::new(u, 0.0, 0.0, -u, -eb.x0 * u, eb.y1 * u),
            // 90 deg CW: px = (y - y0)*u, py = (x - x0)*u
            PageRotation::Deg90 => Affine2D::new(0.0, u, u, 0.0, -eb.y0 * u, -eb.x0 * u),
            // 180 deg CW: px = (x1 - x)*u, py = (y - y0)*u
            PageRotation::Deg180 => Affine2D::new(-u, 0.0, 0.0, u, eb.x1 * u, -eb.y0 * u),
            // 270 deg CW: px = (y1 - y)*u, py = (x1 - x)*u
            PageRotation::Deg270 => Affine2D::new(0.0, -u, -u, 0.0, eb.y1 * u, eb.x1 * u),
        }
    }

    pub fn pdf_to_page(&self, p: PdfPoint) -> PagePoint {
        let (x, y) = self.pdf_to_page_matrix().apply(p.x, p.y);
        PagePoint::new(x, y)
    }

    pub fn page_to_pdf(&self, p: PagePoint) -> PdfPoint {
        let inv = self
            .pdf_to_page_matrix()
            .inverse()
            .unwrap_or(Affine2D::IDENTITY);
        let (x, y) = inv.apply(p.x, p.y);
        PdfPoint::new(x, y)
    }

    pub fn page_to_screen(&self, p: PagePoint) -> ScreenPoint {
        let z = self.zoom.max(1e-4);
        ScreenPoint::new(
            self.page_origin_screen.x + p.x * z,
            self.page_origin_screen.y + p.y * z,
        )
    }

    pub fn screen_to_page(&self, p: ScreenPoint) -> PagePoint {
        let z = self.zoom.max(1e-4);
        PagePoint::new(
            (p.x - self.page_origin_screen.x) / z,
            (p.y - self.page_origin_screen.y) / z,
        )
    }

    pub fn screen_to_physical(&self, p: ScreenPoint) -> PhysicalPixel {
        let ppp = self.pixels_per_point.max(0.25);
        PhysicalPixel::new(p.x * ppp, p.y * ppp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cropbox_rotation_user_unit_and_hidpi_applied_once() {
        let spec = PageBoxSpec {
            media_box: RectPt::new(10.0, 20.0, 605.0, 862.0),
            crop_box: Some(RectPt::new(30.0, 40.0, 530.0, 740.0)),
            rotation: PageRotation::Deg90,
            user_unit: 2.0,
        };
        let xform = PageViewportTransform {
            spec,
            page_origin_screen: ScreenPoint::new(100.0, 50.0),
            zoom: 1.5,
            pixels_per_point: 2.0,
        };

        let (w_pt, h_pt) = xform.page_dimensions_pt();
        assert!((w_pt - 1400.0).abs() < 1e-9);
        assert!((h_pt - 1000.0).abs() < 1e-9);

        for rot in [
            PageRotation::Deg0,
            PageRotation::Deg90,
            PageRotation::Deg180,
            PageRotation::Deg270,
        ] {
            let mut xf = xform;
            xf.spec.rotation = rot;
            let sample_pdf = PdfPoint::new(155.0, 260.0);
            let page_pt = xf.pdf_to_page(sample_pdf);
            let roundtrip_pdf = xf.page_to_pdf(page_pt);
            assert!((roundtrip_pdf.x - sample_pdf.x).abs() < 1e-9);
            assert!((roundtrip_pdf.y - sample_pdf.y).abs() < 1e-9);

            let screen_pt = xf.page_to_screen(page_pt);
            let roundtrip_page = xf.screen_to_page(screen_pt);
            assert!((roundtrip_page.x - page_pt.x).abs() < 1e-9);
            assert!((roundtrip_page.y - page_pt.y).abs() < 1e-9);

            assert!((screen_pt.x - (100.0 + page_pt.x * 1.5)).abs() < 1e-9);
            let phys = xf.screen_to_physical(screen_pt);
            assert!((phys.x - screen_pt.x * 2.0).abs() < 1e-9);
            assert!((phys.y - screen_pt.y * 2.0).abs() < 1e-9);
        }
    }
}
