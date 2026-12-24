use crate::document::{DocumentId, RevisionId};
use crate::geometry::RectPt;

pub const DEFAULT_TILE_SIZE_PX: u32 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileCoord {
    pub col: u32,
    pub row: u32,
    pub scale_milli: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub doc_id: DocumentId,
    pub revision: RevisionId,
    pub page_index: u32,
    pub coord: TileCoord,
}

pub fn compute_visible_tiles(
    page_w_pt: f64,
    page_h_pt: f64,
    visible_page_rect: RectPt,
    effective_scale: f64,
    tile_size_px: u32,
) -> Vec<TileCoord> {
    let scale_milli = (effective_scale * 1000.0).round().max(100.0) as u32;
    let sc = scale_milli as f64 / 1000.0;
    let total_w_px = (page_w_pt * sc).ceil().max(1.0) as u32;
    let total_h_px = (page_h_pt * sc).ceil().max(1.0) as u32;
    let max_cols = total_w_px.div_ceil(tile_size_px).max(1);
    let max_rows = total_h_px.div_ceil(tile_size_px).max(1);

    let c0 = ((visible_page_rect.x0.max(0.0) * sc).floor() as u32 / tile_size_px).min(max_cols - 1);
    let r0 = ((visible_page_rect.y0.max(0.0) * sc).floor() as u32 / tile_size_px).min(max_rows - 1);
    let c1 = ((visible_page_rect.x1.max(0.0) * sc).ceil() as u32)
        .div_ceil(tile_size_px)
        .clamp(c0 + 1, max_cols);
    let r1 = ((visible_page_rect.y1.max(0.0) * sc).ceil() as u32)
        .div_ceil(tile_size_px)
        .clamp(r0 + 1, max_rows);

    let mut out = Vec::new();
    for row in r0..r1 {
        for col in c0..c1 {
            out.push(TileCoord {
                col,
                row,
                scale_milli,
            });
        }
    }
    out
}
