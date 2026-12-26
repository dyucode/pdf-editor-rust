pub mod composite;
pub mod detection;
pub mod font_fit;
pub mod glyph_atlas;
pub mod inference;
pub mod inpaint;
pub mod mask;
pub mod recognition;

pub use composite::{
    clamp_paragraph_raster_dpi, composite_scan_edits_onto_page,
    composite_scan_edits_onto_page_with_atlas,
    composite_scan_edits_onto_page_with_precomputed_atlas, feather_synthesized_patch_rgba,
    rasterize_layout_to_rgba, rasterize_layout_with_optics, rasterize_layout_with_scale,
    render_scan_edits_preview_from_source, render_scan_edits_preview_with_atlas_blocks,
    render_scan_edits_preview_with_optional_atlas, EffectiveScanResolution, ParagraphRaster,
    MAX_PARAGRAPH_PIXELS, MAX_PARAGRAPH_TEXTURE_SIDE,
};
pub use font_fit::{fit_scanned_font_and_optics, ScannedFontFit};
pub use glyph_atlas::{
    extract_canonical_page_glyph_atlas_from_pdf, AuthenticGlyphTemplate, PageGlyphAtlas,
    CANONICAL_GLYPH_ATLAS_DPI,
};
pub use inference::{OcrBackend, OcrBoxResult, OcrPageTimings, TractPaddleOcr};
pub use inpaint::{inpaint_telea_patch, InpaintedPatch};
pub use mask::{build_stroke_and_line_masks, sample_deep_ink_and_paper, InkPaperSample};
