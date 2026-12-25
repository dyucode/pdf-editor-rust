pub mod composite;
pub mod detection;
pub mod inference;
pub mod inpaint;
pub mod mask;
pub mod recognition;

pub use composite::{
    clamp_paragraph_raster_dpi, composite_scan_edits_onto_page, rasterize_layout_to_rgba,
    rasterize_layout_with_scale, EffectiveScanResolution, ParagraphRaster, MAX_PARAGRAPH_PIXELS,
    MAX_PARAGRAPH_TEXTURE_SIDE,
};
pub use inference::{OcrBackend, OcrBoxResult, OcrPageTimings, TractPaddleOcr};
pub use inpaint::{inpaint_telea_patch, InpaintedPatch};
pub use mask::{build_stroke_and_line_masks, sample_deep_ink_and_paper, InkPaperSample};
