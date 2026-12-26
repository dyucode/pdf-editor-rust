use lopdf::Document;

use crate::content::interpreter::extract_page_box_spec;
use crate::content::rewrite::{rewrite_page_streams, StreamReplacement};
use crate::content::xobjects::resolve_page_object_id;
use crate::document::{
    BlockContent, BlockEngineKind, BlockId, DocumentSession, EditableBlock, RevisionId,
    SourceAnchor,
};
use crate::geometry::{PageViewportTransform, ScreenPoint};
use crate::rendering::PageRenderer;
use crate::scan::{
    composite_scan_edits_onto_page_with_precomputed_atlas,
    extract_canonical_page_glyph_atlas_from_pdf, EffectiveScanResolution,
};
use crate::typography::{
    embed_shaped_paragraph, resolve_paragraph_layout, FontCatalog, ParagraphLayout,
};
use crate::{PdfCoreError, Result};

pub fn materialize_revision(
    session: &DocumentSession,
    revision: RevisionId,
    catalog: &mut FontCatalog,
    suppress_extra_block: Option<BlockId>,
) -> Result<Vec<u8>> {
    materialize_revision_for_page(session, revision, catalog, suppress_extra_block, None)
}

/// Materializes `revision`, optionally restricting stream/scan rewriting strictly to `only_page`
/// so single-page interactive previews and PNG exports don't re-rasterize 50 other dirty pages (fixes M13).
pub fn materialize_revision_for_page(
    session: &DocumentSession,
    revision: RevisionId,
    catalog: &mut FontCatalog,
    suppress_extra_block: Option<BlockId>,
    only_page: Option<u32>,
) -> Result<Vec<u8>> {
    let mut doc = Document::load_mem(&session.source_bytes)
        .map_err(|e| PdfCoreError::Parse(format!("Load source_bytes failed: {e}")))?;
    let page_count = doc.get_pages().len() as u32;

    for page_idx in 0..page_count {
        if let Some(target_p) = only_page {
            if page_idx != target_p {
                continue;
            }
        }
        let mut active_blocks: Vec<EditableBlock> = session
            .resolved_dirty_blocks_at_revision(revision, page_idx)
            .into_iter()
            .cloned()
            .collect();

        if let Some(extra_id) = suppress_extra_block {
            if let Some(existing_pos) = active_blocks.iter().position(|b| b.id == extra_id) {
                active_blocks[existing_pos].current = BlockContent::Deleted;
            } else if let Some(orig_blk) = session.block_at_revision(revision, extra_id) {
                if orig_blk.source.page_index() == page_idx {
                    let mut suppressed = orig_blk.clone();
                    suppressed.current = BlockContent::Deleted;
                    suppressed.dirty = true;
                    active_blocks.push(suppressed);
                }
            }
        }

        if active_blocks.is_empty() {
            continue;
        }

        let page_id = resolve_page_object_id(&doc, page_idx)?;
        let box_spec = extract_page_box_spec(&doc, page_id);
        let viewport = PageViewportTransform {
            spec: box_spec,
            page_origin_screen: ScreenPoint::new(0.0, 0.0),
            zoom: 1.0,
            pixels_per_point: 1.0,
        };
        let (page_w_pt, page_h_pt) = viewport.page_dimensions_pt();

        let (vector_blocks, scan_blocks): (Vec<EditableBlock>, Vec<EditableBlock>) = active_blocks
            .into_iter()
            .partition(|b| b.engine == BlockEngineKind::NativeVector);

        // 1. Unified single-pass stream surgery: resolve ALL NativeVector edits AND ALL hidden Tr=3 OCR
        // glyph suppressions from dirty ScanRegion blocks against ONE immutable interpretation (fixes B4 & M3)!
        let mut unified_replacements: Vec<StreamReplacement> = Vec::new();
        for blk in &vector_blocks {
            let suppressed_glyph_uids = match &blk.source {
                SourceAnchor::NativeGlyphs { glyph_ids, .. } => glyph_ids.clone(),
                SourceAnchor::ScanRegion {
                    hidden_ocr_glyph_ids,
                    ..
                } => hidden_ocr_glyph_ids.clone(),
                SourceAnchor::Inserted { .. } => Vec::new(),
            };

            let (replacement_ops_user_space, font_resources) = match &blk.current {
                BlockContent::Deleted => (Vec::new(), Vec::new()),
                BlockContent::Text {
                    spans,
                    line_height_factor,
                    alignment,
                    auto_shrink,
                } => {
                    let layout = resolve_paragraph_layout(
                        catalog,
                        spans,
                        blk.geometry.local_bounds,
                        *line_height_factor,
                        *alignment,
                        *auto_shrink,
                    );
                    let embedded = embed_shaped_paragraph(
                        &mut doc,
                        page_id,
                        catalog,
                        &layout,
                        &blk.geometry,
                        &viewport,
                    )?;
                    (embedded.operations_user_space, embedded.font_resources)
                }
            };

            unified_replacements.push(StreamReplacement {
                suppressed_glyph_uids,
                replacement_ops_user_space,
                font_resources,
            });
        }

        let mut all_hidden_scan_uids: Vec<u64> = Vec::new();
        for sblk in &scan_blocks {
            if let SourceAnchor::ScanRegion {
                hidden_ocr_glyph_ids,
                ..
            } = &sblk.source
            {
                all_hidden_scan_uids.extend_from_slice(hidden_ocr_glyph_ids);
            } else if let SourceAnchor::NativeGlyphs { glyph_ids, .. } = &sblk.source {
                all_hidden_scan_uids.extend_from_slice(glyph_ids);
            }
        }
        if !all_hidden_scan_uids.is_empty() {
            unified_replacements.push(StreamReplacement {
                suppressed_glyph_uids: all_hidden_scan_uids,
                replacement_ops_user_space: Vec::new(),
                font_resources: Vec::new(),
            });
        }

        if !unified_replacements.is_empty() {
            rewrite_page_streams(&mut doc, page_idx, &unified_replacements)?;
        }

        // 2. Materialize ScannedImage / ManualRegionOnly edits from clean raster
        if !scan_blocks.is_empty() {
            // R3-B2: Validate every scan replacement layout BEFORE rasterizing or modifying the page!
            let mut shaped_layouts: Vec<Option<ParagraphLayout>> =
                Vec::with_capacity(scan_blocks.len());
            for blk in &scan_blocks {
                let lay = match &blk.current {
                    BlockContent::Deleted => None,
                    BlockContent::Text {
                        spans,
                        line_height_factor,
                        alignment,
                        auto_shrink,
                    } => {
                        let resolved =
                            crate::typography::resolve_paragraph_layout_with_horiz_scale(
                                catalog,
                                spans,
                                blk.geometry.local_bounds,
                                *line_height_factor,
                                *alignment,
                                *auto_shrink,
                                blk.scan_params.horiz_scale_pct,
                            );
                        if !resolved.missing_characters.is_empty()
                            && blk.active_synthesized_patch().is_none()
                        {
                            return Err(PdfCoreError::FontUnavailable(format!(
                                "扫描替换文本包含当前可用字体缺失的字符：{:?}，已阻止缺字保存",
                                resolved.missing_characters
                            )));
                        }
                        Some(resolved)
                    }
                };
                shaped_layouts.push(lay);
            }

            let interp = crate::content::interpret_page(&doc, page_idx)?;
            let target_dpi = if let Some(biggest_img) = interp
                .images
                .iter()
                .max_by_key(|im| (im.pixel_width as u64) * (im.pixel_height as u64))
            {
                EffectiveScanResolution::from_image_and_page(
                    biggest_img.pixel_width,
                    biggest_img.pixel_height,
                    page_w_pt,
                    page_h_pt,
                )
                .chosen_dpi
                .clamp(144, 360) as f32
            } else {
                216.0
            };

            let source_for_scan = if vector_blocks.is_empty() {
                session.source_bytes.to_vec()
            } else {
                let mut tmp = Vec::with_capacity(session.source_bytes.len() + 16_384);
                doc.save_to(&mut tmp).map_err(|e| {
                    PdfCoreError::Parse(format!("Serialize intermediate hybrid PDF failed: {e}"))
                })?;
                tmp
            };

            let base_rgba =
                PageRenderer::render_full_page_pdf_bytes(&source_for_scan, page_idx, target_dpi)?;
            let base_rgb = base_rgba.to_rgb_image();

            let pairs: Vec<(&EditableBlock, Option<&ParagraphLayout>)> = scan_blocks
                .iter()
                .zip(shaped_layouts.iter())
                .map(|(b, l)| (b, l.as_ref()))
                .collect();
            let atlas_blocks = session.atlas_source_blocks_at_revision(revision, page_idx);
            let any_wants_atlas = scan_blocks
                .iter()
                .any(|b| b.scan_params.prefer_same_page_glyphs && b.active_synthesized_patch().is_none());
            let canonical_atlas = if any_wants_atlas {
                Some(extract_canonical_page_glyph_atlas_from_pdf(
                    &session.source_bytes,
                    page_idx,
                    &atlas_blocks,
                    session.ocr_atlas_generation(),
                )?)
            } else {
                None
            };

            composite_scan_edits_onto_page_with_precomputed_atlas(
                &mut doc,
                page_idx,
                &base_rgb,
                &pairs,
                &atlas_blocks,
                canonical_atlas.as_ref(),
                catalog,
            )?;
        }
    }

    let mut out = Vec::with_capacity(session.source_bytes.len() + 32_768);
    doc.save_to(&mut out)
        .map_err(|e| PdfCoreError::Parse(format!("Serialize materialized PDF failed: {e}")))?;
    Ok(out)
}
