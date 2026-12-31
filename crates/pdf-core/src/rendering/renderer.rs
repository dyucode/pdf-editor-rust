use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::kurbo::Affine;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use image::RgbImage;
use lopdf::{Document, LoadOptions};

use crate::content::{reconstruct_paragraphs, LayoutGranularity};
use crate::document::{BlockId, DocumentId, DocumentSession, RevisionId};
use crate::export::materialize::materialize_revision_for_page;
use crate::typography::FontCatalog;
use crate::{PdfCoreError, Result};

use super::tiles::TileCoord;

#[derive(Debug, Clone)]
pub struct RgbaBitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaBitmap {
    pub fn byte_len(&self) -> usize {
        self.pixels.len()
    }

    pub fn to_rgb_image(&self) -> RgbImage {
        let mut rgb = Vec::with_capacity((self.width * self.height * 3) as usize);
        for chunk in self.pixels.chunks_exact(4) {
            rgb.push(chunk[0]);
            rgb.push(chunk[1]);
            rgb.push(chunk[2]);
        }
        RgbImage::from_raw(self.width, self.height, rgb)
            .unwrap_or_else(|| RgbImage::new(self.width.max(1), self.height.max(1)))
    }
}

pub fn open_pdf_session(
    doc_id: DocumentId,
    raw_pdf_bytes: Vec<u8>,
    password: Option<&str>,
    granularity: LayoutGranularity,
) -> Result<(DocumentSession, u32, bool)> {
    let pw = password.unwrap_or("");
    // First check with hayro-syntax (handles xref fallback & crypto validation)
    if let Err(e) = Pdf::new_with_password(raw_pdf_bytes.clone(), pw) {
        return match e {
            LoadPdfError::Decryption(_) => Err(PdfCoreError::Encrypted(
                "此 PDF 受打开密码或不支持的加密算法保护".to_string(),
            )),
            LoadPdfError::Invalid => Err(PdfCoreError::Parse("无效或已损坏的 PDF 文件".to_string())),
        };
    }

    let mut doc = Document::load_mem_with_options(&raw_pdf_bytes, LoadOptions::with_password(pw))
        .map_err(|e| PdfCoreError::Parse(format!("lopdf 解析失败: {e}")))?;

    let mut was_unlocked = false;
    let effective_bytes = if doc.is_encrypted() {
        doc.decrypt(pw)
            .map_err(|e| PdfCoreError::Encrypted(format!("解密 PDF 内容流失败: {e}")))?;
        doc.trailer.remove(b"Encrypt");
        doc.encryption_state = None;
        let mut clean = Vec::with_capacity(raw_pdf_bytes.len());
        doc.save_to(&mut clean)
            .map_err(|e| PdfCoreError::Parse(format!("序列化已解锁 PDF 失败: {e}")))?;
        doc = Document::load_mem(&clean)
            .map_err(|e| PdfCoreError::Parse(format!("重载已解锁 PDF 失败: {e}")))?;
        was_unlocked = true;
        clean
    } else if doc.was_encrypted() {
        // R2-B2: lopdf 0.48.0 auto-decrypts empty-user-password PDFs during `load_mem`,
        // leaving `is_encrypted() == false` while `was_encrypted() == true`!
        doc.trailer.remove(b"Encrypt");
        doc.encryption_state = None;
        let mut clean = Vec::with_capacity(raw_pdf_bytes.len());
        doc.save_to(&mut clean)
            .map_err(|e| PdfCoreError::Parse(format!("序列化自动解密 PDF 失败: {e}")))?;
        doc = Document::load_mem(&clean)
            .map_err(|e| PdfCoreError::Parse(format!("重载自动解密 PDF 失败: {e}")))?;
        was_unlocked = true;
        clean
    } else {
        raw_pdf_bytes
    };

    let pages_map = doc.get_pages();
    let page_count = pages_map.len() as u32;
    if page_count == 0 {
        return Err(PdfCoreError::Parse("PDF 页数为空".to_string()));
    }

    let mut all_blocks = Vec::new();
    let mut next_block_id = 1u64;
    for (page_idx, (&_page_num, &page_id)) in pages_map.iter().enumerate() {
        let interp = crate::content::interpret_page_with_id(&doc, page_idx as u32, page_id)?;
        let blocks = reconstruct_paragraphs(&interp, granularity, next_block_id);
        if let Some(last) = blocks.last() {
            next_block_id = last.id.0 + 1;
        }
        all_blocks.extend(blocks);
    }

    let session = DocumentSession::new(doc_id, effective_bytes, all_blocks);
    Ok((session, page_count, was_unlocked))
}

/// Maximum full-page raster pixel budget (`12,582,912` px = `48 MiB` RGBA), allowing full 360 DPI
/// on A4 while preventing multi-GiB OOM allocations on 200-inch poster or `/UserUnit` pages (fixes R3-M3).
const MAX_FULL_PAGE_PIXELS: f64 = (48 * 1024 * 1024 / 4) as f64;

/// Worker-local renderer wrapping pure-Rust `hayro` (`RenderCache` stays strictly call/thread-local).
pub struct PageRenderer;

impl PageRenderer {
    fn render_pixmap(pdf_bytes: &[u8], page_index: u32, dpi: f32) -> Result<Pixmap> {
        let pdf = Pdf::new(pdf_bytes.to_vec())
            .map_err(|e| PdfCoreError::Render(format!("hayro load failed: {e}")))?;
        let pages = pdf.pages();
        let page = pages
            .get(page_index as usize)
            .ok_or_else(|| PdfCoreError::Render(format!("Page {page_index} out of bounds")))?;

        let (pw, ph) = page.render_dimensions();
        let page_area = (pw as f64).max(1.0) * (ph as f64).max(1.0);
        let max_budget_scale = (MAX_FULL_PAGE_PIXELS / page_area).sqrt();
        let desired_scale = (dpi as f64 / 72.0).clamp(0.001, 8.5);
        let scale = (desired_scale.min(max_budget_scale) as f32).max(0.001);
        let cache = RenderCache::new();
        let interp_settings = InterpreterSettings::default();
        let render_settings = RenderSettings::default();
        let pix_settings = PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        };
        Ok(hayro::render(
            page,
            &cache,
            &interp_settings,
            &render_settings,
            &pix_settings,
        ))
    }

    pub fn render_full_page_pdf_bytes(
        pdf_bytes: &[u8],
        page_index: u32,
        dpi: f32,
    ) -> Result<RgbaBitmap> {
        let pixmap = Self::render_pixmap(pdf_bytes, page_index, dpi)?;
        let width = pixmap.width() as u32;
        let height = pixmap.height() as u32;
        let pixels = pixmap.data_as_u8_slice().to_vec();
        Ok(RgbaBitmap {
            width,
            height,
            pixels,
        })
    }

    pub fn render_tile_pdf_bytes(
        pdf_bytes: &[u8],
        page_index: u32,
        coord: TileCoord,
        tile_size_px: u32,
    ) -> Result<RgbaBitmap> {
        let pdf = Pdf::new(pdf_bytes.to_vec())
            .map_err(|e| PdfCoreError::Render(format!("hayro load failed: {e}")))?;
        let pages = pdf.pages();
        let page = pages
            .get(page_index as usize)
            .ok_or_else(|| PdfCoreError::Render(format!("Page {page_index} out of bounds")))?;

        let scale = (coord.scale_milli as f64 / 1000.0).clamp(0.1, 10.0);
        let (pw, ph) = page.render_dimensions();
        let total_w = ((pw as f64 * scale).ceil() as u32).max(1);
        let total_h = ((ph as f64 * scale).ceil() as u32).max(1);

        let origin_x = coord.col * tile_size_px;
        let origin_y = coord.row * tile_size_px;
        let tw = tile_size_px.min(total_w.saturating_sub(origin_x)).max(1) as u16;
        let th = tile_size_px.min(total_h.saturating_sub(origin_y)).max(1) as u16;

        let cache = RenderCache::new();
        let mut ctx = RenderContext::new(tw, th);
        let transform = Affine::translate((-(origin_x as f64), -(origin_y as f64)))
            * Affine::scale(scale)
            * page.initial_transform(true).to_kurbo();

        hayro::render_into(
            page,
            &cache,
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &mut ctx,
            transform,
        );
        ctx.flush();

        let mut pixmap = Pixmap::new(tw, th);
        ctx.render_with(
            &mut pixmap,
            &mut Resources::default(),
            RasterizerSettings {
                target_init: TargetInit::Clear(WHITE),
                ..Default::default()
            },
        );

        Ok(RgbaBitmap {
            width: tw as u32,
            height: th as u32,
            pixels: pixmap.data_as_u8_slice().to_vec(),
        })
    }

    pub fn render_clean_editing_surface(
        session: &DocumentSession,
        revision: RevisionId,
        page_index: u32,
        editing_block_id: BlockId,
        dpi: f32,
        catalog: &mut FontCatalog,
    ) -> Result<RgbaBitmap> {
        let suppressed_pdf = materialize_revision_for_page(
            session,
            revision,
            catalog,
            Some(editing_block_id),
            Some(page_index),
        )?;
        Self::render_full_page_pdf_bytes(&suppressed_pdf, page_index, dpi)
    }

    pub fn export_page_png_bytes(
        session: &DocumentSession,
        revision: RevisionId,
        page_index: u32,
        dpi: f32,
        catalog: &mut FontCatalog,
    ) -> Result<Vec<u8>> {
        let materialized =
            materialize_revision_for_page(session, revision, catalog, None, Some(page_index))?;
        let pixmap = Self::render_pixmap(&materialized, page_index, dpi)?;
        pixmap
            .into_png()
            .map_err(|e| PdfCoreError::Render(format!("PNG encode failed: {e}")))
    }
}
