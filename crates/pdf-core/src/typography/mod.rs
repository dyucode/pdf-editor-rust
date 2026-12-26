pub mod caret;
pub mod embedding;
pub mod font_match;
pub mod paragraph;
pub mod shaping;

pub use caret::{CaretAffinity, CaretNavigator, CaretStop};
pub use embedding::{embed_shaped_paragraph, EmbeddedParagraphOps};
pub use font_match::{FontCatalog, FontFaceEntry, FontFaceKey, FontMatchQuality, FontMatchResult};
pub use paragraph::{
    LineLayout, OverflowInfo, ParagraphLayout, ParagraphLayoutMode, PositionedGlyph, TextCluster,
};
pub use shaping::{
    fit_paragraph_font_scale, fit_paragraph_font_scale_with_horiz_scale, resolve_paragraph_layout,
    resolve_paragraph_layout_with_horiz_scale, shape_paragraph, shape_paragraph_with_horiz_scale,
};
