use crate::document::ColorRgba;
use crate::geometry::Affine2D;

#[derive(Debug, Clone)]
pub struct TextState {
    pub font_resource: Vec<u8>,
    pub font_size: f64,
    pub char_space: f64,
    pub word_space: f64,
    pub horiz_scale: f64,
    pub leading: f64,
    pub render_mode: i32,
    pub rise: f64,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            font_resource: Vec::new(),
            font_size: 12.0,
            char_space: 0.0,
            word_space: 0.0,
            horiz_scale: 100.0,
            leading: 0.0,
            render_mode: 0,
            rise: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TextMatrices {
    pub tm: Affine2D,
    pub tlm: Affine2D,
}

impl Default for TextMatrices {
    fn default() -> Self {
        Self {
            tm: Affine2D::IDENTITY,
            tlm: Affine2D::IDENTITY,
        }
    }
}

impl TextMatrices {
    pub fn reset(&mut self) {
        self.tm = Affine2D::IDENTITY;
        self.tlm = Affine2D::IDENTITY;
    }

    pub fn set_tm(&mut self, m: Affine2D) {
        self.tm = m;
        self.tlm = m;
    }

    pub fn move_line(&mut self, tx: f64, ty: f64) {
        self.tlm = Affine2D::translate(tx, ty).then(self.tlm);
        self.tm = self.tlm;
    }

    pub fn advance_glyph(&mut self, tx: f64) {
        self.tm = Affine2D::translate(tx, 0.0).then(self.tm);
    }
}

#[derive(Debug, Clone)]
pub struct GraphicsState {
    pub ctm: Affine2D,
    pub fill_color: ColorRgba,
    pub stroke_color: ColorRgba,
    pub fill_alpha: f32,
    pub has_clip: bool,
    pub text: TextState,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Affine2D::IDENTITY,
            fill_color: ColorRgba::BLACK,
            stroke_color: ColorRgba::BLACK,
            fill_alpha: 1.0,
            has_clip: false,
            text: TextState::default(),
        }
    }
}
