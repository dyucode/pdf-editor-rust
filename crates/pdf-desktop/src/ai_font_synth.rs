use std::io::Cursor;
use std::time::Duration;

use base64::Engine;
use image::imageops::FilterType;
use image::{GenericImageView, ImageFormat};
use pdf_core::content::interpreter::extract_page_box_spec;
use pdf_core::content::xobjects::resolve_page_object_id;
use pdf_core::document::{BlockId, DocumentSession, ScanRepairParams, SourceAnchor};
use pdf_core::geometry::{PageViewportTransform, RectPt, ScreenPoint};
use pdf_core::rendering::PageRenderer;
use pdf_core::scan::inpaint_telea_patch;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AiFontProviderKind {
    #[default]
    Disabled,
    LocalHttp,
    OpenAiCompatible,
    GeminiApi,
}

impl AiFontProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "未启用（纯本地 Rust 离线算法）",
            Self::LocalHttp => "本地模型服务（Local HTTP / FontDiffuser / Ollama）",
            Self::OpenAiCompatible => "OpenAI 兼容图像接口（自定义 Base URL / API Key）",
            Self::GeminiApi => "Google Gemini 图像编辑接口（Nano Banana）",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::Disabled => "未配置 AI",
            Self::LocalHttp => "本地模型",
            Self::OpenAiCompatible => "OpenAI API",
            Self::GeminiApi => "Gemini API",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiFontProviderConfig {
    pub kind: AiFontProviderKind,
    pub endpoint_url: String,
    pub api_key: String,
    pub model_name: String,
    pub timeout_secs: u64,
    pub persist_api_key: bool,
}

impl Default for AiFontProviderConfig {
    fn default() -> Self {
        Self {
            kind: AiFontProviderKind::Disabled,
            endpoint_url: "http://127.0.0.1:8090/v1/synthesize-font".to_string(),
            api_key: String::new(),
            model_name: "fontdiffuser-v1".to_string(),
            timeout_secs: 90,
            persist_api_key: true,
        }
    }
}

impl AiFontProviderConfig {
    pub fn apply_preset_if_switching(&mut self, new_kind: AiFontProviderKind) {
        if self.kind == new_kind {
            return;
        }
        self.kind = new_kind;
        match new_kind {
            AiFontProviderKind::Disabled => {}
            AiFontProviderKind::LocalHttp => {
                if self.endpoint_url.is_empty()
                    || self.endpoint_url.contains("openai.com")
                    || self.endpoint_url.contains("googleapis.com")
                {
                    self.endpoint_url = "http://127.0.0.1:8090/v1/synthesize-font".to_string();
                }
                if self.model_name.is_empty()
                    || self.model_name.starts_with("gpt-")
                    || self.model_name.starts_with("gemini-")
                {
                    self.model_name = "fontdiffuser-v1".to_string();
                }
            }
            AiFontProviderKind::OpenAiCompatible => {
                if self.endpoint_url.is_empty()
                    || self.endpoint_url.contains("127.0.0.1:8090")
                    || self.endpoint_url.contains("googleapis.com")
                {
                    self.endpoint_url = "https://api.openai.com/v1".to_string();
                }
                if self.model_name.is_empty()
                    || self.model_name == "fontdiffuser-v1"
                    || self.model_name.starts_with("gemini-")
                {
                    self.model_name = "gpt-image-1".to_string();
                }
            }
            AiFontProviderKind::GeminiApi => {
                if self.endpoint_url.is_empty()
                    || self.endpoint_url.contains("127.0.0.1:8090")
                    || self.endpoint_url.contains("openai.com")
                {
                    self.endpoint_url = "https://generativelanguage.googleapis.com".to_string();
                }
                if self.model_name.is_empty()
                    || self.model_name == "fontdiffuser-v1"
                    || self.model_name.starts_with("gpt-")
                {
                    self.model_name = "gemini-nano-banana-2.1".to_string();
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct FontSynthesisRequest {
    pub reference_crop_png: Vec<u8>,
    pub clean_background_png: Vec<u8>,
    pub source_text: String,
    pub target_text: String,
    pub target_width_px: u32,
    pub target_height_px: u32,
}

#[derive(Debug, Clone)]
pub struct FontSynthesisResponse {
    pub rgba_width: u32,
    pub rgba_height: u32,
    pub rgba_pixels: Vec<u8>,
    pub provider_label: String,
}

pub trait FontSynthesisProvider: Send + Sync {
    fn synthesize(&self, req: &FontSynthesisRequest) -> Result<FontSynthesisResponse, String>;
}

pub fn synthesize_with_config(
    cfg: &AiFontProviderConfig,
    req: &FontSynthesisRequest,
) -> Result<FontSynthesisResponse, String> {
    let provider: Box<dyn FontSynthesisProvider> = match cfg.kind {
        AiFontProviderKind::Disabled => {
            return Err("尚未启用 AI 字体复现接口，请先在设置中选择本地模型或外部 API".to_string());
        }
        AiFontProviderKind::LocalHttp => Box::new(LocalHttpFontProvider { cfg: cfg.clone() }),
        AiFontProviderKind::OpenAiCompatible => {
            Box::new(OpenAiCompatibleFontProvider { cfg: cfg.clone() })
        }
        AiFontProviderKind::GeminiApi => Box::new(GeminiFontProvider { cfg: cfg.clone() }),
    };
    provider.synthesize(req)
}

fn build_style_transfer_prompt(req: &FontSynthesisRequest) -> String {
    format!(
        "Task: Scanned document font style reproduction. Image 1 is the original scanned text reference (original text: \"{}\") showing the exact target typeface, stroke terminals, weight, ink color, optical blur, and scanner texture. Image 2 is the clean erased paper background patch ({}x{} px) where the replacement text belongs. Render ONLY the exact replacement text \"{}\" onto Image 2 (keeping identical {}x{} dimensions and paper background), matching Image 1's exact font family, stroke thickness, ink color, and scan sharpness. Do not add extra words, borders, or annotations.",
        req.source_text.trim(),
        req.target_width_px,
        req.target_height_px,
        req.target_text.trim(),
        req.target_width_px,
        req.target_height_px,
    )
}

fn build_agent(timeout_secs: u64) -> ureq::Agent {
    let secs = timeout_secs.clamp(5, 600);
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15.min(secs)))
        .timeout_read(Duration::from_secs(secs))
        .timeout_write(Duration::from_secs(30.min(secs)))
        .build()
}

fn extract_base64_image_from_json(val: &serde_json::Value) -> Option<String> {
    if let Some(s) = val.get("image_base64").and_then(|v| v.as_str()) {
        return Some(s.to_string());
    }
    if let Some(s) = val.get("b64_json").and_then(|v| v.as_str()) {
        return Some(s.to_string());
    }
    if let Some(s) = val
        .get("output_image")
        .and_then(|o| o.get("data"))
        .and_then(|v| v.as_str())
    {
        return Some(s.to_string());
    }
    // Official Gemini Interactions API `steps[*].content[*]` (`type == "image"`)
    if let Some(steps) = val.get("steps").and_then(|v| v.as_array()) {
        for step in steps.iter().rev() {
            if let Some(contents) = step.get("content").and_then(|v| v.as_array()) {
                for item in contents.iter().rev() {
                    let is_img = item
                        .get("type")
                        .and_then(|t| t.as_str())
                        .is_some_and(|t| t == "image");
                    if is_img {
                        if let Some(d) = item.get("data").and_then(|v| v.as_str()) {
                            return Some(d.to_string());
                        }
                    }
                }
            }
        }
    }
    // OpenAI `/v1/images/edits` & `/v1/images/generations` `data[0].b64_json`
    if let Some(arr) = val.get("data").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.get("b64_json").and_then(|v| v.as_str()) {
                return Some(s.to_string());
            }
        }
    }
    // Ollama / Stable Diffusion WebUI `images[0]`
    if let Some(arr) = val.get("images").and_then(|v| v.as_array()) {
        if let Some(s) = arr.first().and_then(|v| v.as_str()) {
            return Some(s.to_string());
        }
    }
    None
}

fn decode_and_normalize_response_image(
    b64_raw: &str,
    target_w: u32,
    target_h: u32,
    provider_label: &str,
) -> Result<FontSynthesisResponse, String> {
    let trimmed = b64_raw.trim();
    let payload = if let Some(idx) = trimmed.find(";base64,") {
        &trimmed[idx + 8..]
    } else {
        trimmed
    };
    let clean_b64: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(clean_b64)
        .map_err(|e| format!("{provider_label} 返回的 Base64 图像解码失败: {e}"))?;
    let dyn_img = image::load_from_memory(&bytes)
        .map_err(|e| format!("{provider_label} 返回的图像格式无法解析: {e}"))?;
    let tw = target_w.clamp(4, 4096);
    let th = target_h.clamp(4, 4096);
    let rgba = if dyn_img.width() == tw && dyn_img.height() == th {
        dyn_img.to_rgba8()
    } else {
        dyn_img.resize_exact(tw, th, FilterType::Lanczos3).to_rgba8()
    };
    Ok(FontSynthesisResponse {
        rgba_width: tw,
        rgba_height: th,
        rgba_pixels: rgba.into_raw(),
        provider_label: provider_label.to_string(),
    })
}

fn format_ureq_error(label: &str, err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let detail = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| {
                    v.get("error")
                        .and_then(|e| e.get("message").or(Some(e)))
                        .map(|m| m.to_string())
                })
                .unwrap_or_else(|| body.chars().take(180).collect());
            format!("{label} 接口返回 HTTP {code}: {detail}")
        }
        ureq::Error::Transport(t) => format!("{label} 网络连接失败: {t}"),
    }
}

pub struct LocalHttpFontProvider {
    pub cfg: AiFontProviderConfig,
}

impl FontSynthesisProvider for LocalHttpFontProvider {
    fn synthesize(&self, req: &FontSynthesisRequest) -> Result<FontSynthesisResponse, String> {
        let url = self.cfg.endpoint_url.trim();
        if url.is_empty() {
            return Err("本地模型接口 URL 不能为空".into());
        }
        let ref_b64 = base64::engine::general_purpose::STANDARD.encode(&req.reference_crop_png);
        let bg_b64 = base64::engine::general_purpose::STANDARD.encode(&req.clean_background_png);
        let prompt = build_style_transfer_prompt(req);

        let body = serde_json::json!({
            "model": self.cfg.model_name.trim(),
            "prompt": prompt,
            "stream": false,
            "source_text": req.source_text,
            "target_text": req.target_text,
            "target_width": req.target_width_px,
            "target_height": req.target_height_px,
            "reference_image_base64": ref_b64,
            "clean_background_base64": bg_b64,
            "images": [ref_b64, bg_b64],
        });

        let agent = build_agent(self.cfg.timeout_secs);
        let mut request = agent.post(url).set("Content-Type", "application/json");
        if !self.cfg.api_key.trim().is_empty() {
            request = request.set(
                "Authorization",
                &format!("Bearer {}", self.cfg.api_key.trim()),
            );
        }
        let resp = request
            .send_json(body)
            .map_err(|e| format_ureq_error("本地模型", e))?;
        let val: serde_json::Value = resp
            .into_json()
            .map_err(|e| format!("本地模型响应 JSON 解析失败: {e}"))?;
        let b64 = extract_base64_image_from_json(&val).ok_or_else(|| {
            "本地模型未返回有效图像字段（需包含 image_base64 / b64_json / images）".to_string()
        })?;
        decode_and_normalize_response_image(
            &b64,
            req.target_width_px,
            req.target_height_px,
            "本地模型",
        )
    }
}

pub struct OpenAiCompatibleFontProvider {
    pub cfg: AiFontProviderConfig,
}

impl FontSynthesisProvider for OpenAiCompatibleFontProvider {
    fn synthesize(&self, req: &FontSynthesisRequest) -> Result<FontSynthesisResponse, String> {
        let base = self.cfg.endpoint_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("OpenAI 兼容接口地址不能为空".into());
        }
        if self.cfg.api_key.trim().is_empty() {
            return Err("请先在 AI 接口设置中填写 API Key".into());
        }
        let url = if base.ends_with("/images/edits")
            || base.ends_with("/images/generations")
            || base.ends_with("/responses")
        {
            base.to_string()
        } else {
            format!("{base}/images/edits")
        };

        let model = if self.cfg.model_name.trim().is_empty() {
            "gpt-image-1"
        } else {
            self.cfg.model_name.trim()
        };
        let prompt = build_style_transfer_prompt(req);
        let agent = build_agent(self.cfg.timeout_secs);

        let resp = if url.ends_with("/images/generations") {
            let body = serde_json::json!({
                "model": model,
                "prompt": prompt,
                "response_format": "b64_json",
            });
            agent
                .post(&url)
                .set("Authorization", &format!("Bearer {}", self.cfg.api_key.trim()))
                .set("Content-Type", "application/json")
                .send_json(body)
                .map_err(|e| format_ureq_error("OpenAI API", e))?
        } else {
            // Standard OpenAI `/v1/images/edits` multipart/form-data with both reference & background PNGs
            let boundary = format!("----PdfEditorFontBoundary{}", std::process::id());
            let mut mp = Vec::with_capacity(
                req.reference_crop_png.len() + req.clean_background_png.len() + 2048,
            );
            let write_field = |buf: &mut Vec<u8>, name: &str, val: &str| {
                buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
                buf.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n")
                        .as_bytes(),
                );
            };
            let write_png = |buf: &mut Vec<u8>, field: &str, filename: &str, data: &[u8]| {
                buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
                buf.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: image/png\r\n\r\n"
                    )
                    .as_bytes(),
                );
                buf.extend_from_slice(data);
                buf.extend_from_slice(b"\r\n");
            };
            write_field(&mut mp, "model", model);
            write_field(&mut mp, "prompt", &prompt);
            write_field(&mut mp, "response_format", "b64_json");
            write_png(&mut mp, "image[]", "reference_font.png", &req.reference_crop_png);
            write_png(&mut mp, "image[]", "clean_paper.png", &req.clean_background_png);
            mp.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

            agent
                .post(&url)
                .set("Authorization", &format!("Bearer {}", self.cfg.api_key.trim()))
                .set(
                    "Content-Type",
                    &format!("multipart/form-data; boundary={boundary}"),
                )
                .send_bytes(&mp)
                .map_err(|e| format_ureq_error("OpenAI API", e))?
        };

        let val: serde_json::Value = resp
            .into_json()
            .map_err(|e| format!("OpenAI 兼容接口响应 JSON 解析失败: {e}"))?;
        let b64 = extract_base64_image_from_json(&val)
            .ok_or_else(|| "OpenAI 兼容接口未返回 data[0].b64_json 图像数据".to_string())?;
        decode_and_normalize_response_image(
            &b64,
            req.target_width_px,
            req.target_height_px,
            "OpenAI API",
        )
    }
}

pub struct GeminiFontProvider {
    pub cfg: AiFontProviderConfig,
}

impl FontSynthesisProvider for GeminiFontProvider {
    fn synthesize(&self, req: &FontSynthesisRequest) -> Result<FontSynthesisResponse, String> {
        let base = self.cfg.endpoint_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("Gemini API 地址不能为空".into());
        }
        if self.cfg.api_key.trim().is_empty() {
            return Err("请先在 AI 接口设置中填写 Gemini API Key".into());
        }
        let url = if base.contains("/interactions") {
            base.to_string()
        } else {
            format!("{base}/v1beta/interactions")
        };
        let model = if self.cfg.model_name.trim().is_empty() {
            "gemini-nano-banana-2.1"
        } else {
            self.cfg.model_name.trim()
        };

        let ref_b64 = base64::engine::general_purpose::STANDARD.encode(&req.reference_crop_png);
        let bg_b64 = base64::engine::general_purpose::STANDARD.encode(&req.clean_background_png);
        let prompt = build_style_transfer_prompt(req);

        let body = serde_json::json!({
            "model": model,
            "input": [
                { "type": "text", "text": prompt },
                { "type": "image", "mime_type": "image/png", "data": ref_b64 },
                { "type": "image", "mime_type": "image/png", "data": bg_b64 }
            ],
            "response_format": {
                "type": "image",
                "mime_type": "image/png"
            }
        });

        let agent = build_agent(self.cfg.timeout_secs);
        let resp = agent
            .post(&url)
            .set("x-goog-api-key", self.cfg.api_key.trim())
            .set("Api-Revision", "2026-05-20")
            .set("Content-Type", "application/json")
            .send_json(body)
            .map_err(|e| format_ureq_error("Gemini API", e))?;
        let val: serde_json::Value = resp
            .into_json()
            .map_err(|e| format!("Gemini API 响应 JSON 解析失败: {e}"))?;
        let b64 = extract_base64_image_from_json(&val)
            .ok_or_else(|| "Gemini API 响应中未找到生成的图像内容".to_string())?;
        decode_and_normalize_response_image(
            &b64,
            req.target_width_px,
            req.target_height_px,
            "Gemini API",
        )
    }
}

/// Extracts the original scanned text crop (`reference_crop_png`) and the Telea-repaired clean paper
/// background (`clean_background_png`) from `session` so an AI provider can reproduce the exact scanned style.
pub fn prepare_synthesis_request_from_session(
    session: &DocumentSession,
    page_index: u32,
    block_id: BlockId,
    target_text: &str,
    target_rect_pt: RectPt,
    scan_params: &ScanRepairParams,
) -> Result<FontSynthesisRequest, String> {
    if target_text.trim().is_empty() {
        return Err("目标文字为空，无需调用 AI 字体复现（如需擦除请使用「智能擦除」）".into());
    }
    let blk = session
        .block(block_id)
        .ok_or_else(|| "未找到当前扫描文本块".to_string())?;
    let source_text = blk.original_content.plain_text();
    let orig_rect_pt = match &blk.source {
        SourceAnchor::ScanRegion {
            original_bounds, ..
        }
        | SourceAnchor::NativeGlyphs {
            original_bounds, ..
        } => *original_bounds,
        SourceAnchor::Inserted { .. } => target_rect_pt,
    };

    let doc = lopdf::Document::load_mem(&session.source_bytes)
        .map_err(|e| format!("解析源 PDF 失败: {e}"))?;
    let pid = resolve_page_object_id(&doc, page_index).map_err(|e| e.to_string())?;
    let spec = extract_page_box_spec(&doc, pid);
    let vp = PageViewportTransform {
        spec,
        page_origin_screen: ScreenPoint::new(0.0, 0.0),
        zoom: 1.0,
        pixels_per_point: 1.0,
    };
    let (pw_pt, ph_pt) = vp.page_dimensions_pt();
    let page_domain = RectPt::new(0.0, 0.0, pw_pt.max(1.0), ph_pt.max(1.0));

    let bmp = PageRenderer::render_full_page_pdf_bytes(&session.source_bytes, page_index, 240.0)
        .map_err(|e| format!("渲染源扫描页失败: {e}"))?;
    let rgb = bmp.to_rgb_image();
    let (iw, ih) = (rgb.width(), rgb.height());
    let sx = iw as f64 / pw_pt.max(1.0);
    let sy = ih as f64 / ph_pt.max(1.0);

    // 1. Reference crop showing original scanned font strokes
    let ref_pt = orig_rect_pt
        .expand(3.0)
        .intersection(&page_domain)
        .unwrap_or(RectPt::new(0.0, 0.0, pw_pt.min(120.0), ph_pt.min(40.0)));
    let rx0 = ((ref_pt.x0 * sx).floor().max(0.0) as u32).min(iw.saturating_sub(2));
    let ry0 = ((ref_pt.y0 * sy).floor().max(0.0) as u32).min(ih.saturating_sub(2));
    let rx1 = ((ref_pt.x1 * sx).ceil() as u32).clamp(rx0 + 2, iw);
    let ry1 = ((ref_pt.y1 * sy).ceil() as u32).clamp(ry0 + 2, ih);
    let ref_crop = rgb.view(rx0, ry0, rx1 - rx0, ry1 - ry0).to_image();
    let mut ref_png = Cursor::new(Vec::new());
    ref_crop
        .write_to(&mut ref_png, ImageFormat::Png)
        .map_err(|e| format!("编码参考截图失败: {e}"))?;

    // 2. Clean repaired background crop matching `target_rect_pt`
    let dst_pt = target_rect_pt
        .intersection(&page_domain)
        .ok_or_else(|| "当前文本框超出页面范围".to_string())?;
    let dx0 = ((dst_pt.x0 * sx).floor().max(0.0) as u32).min(iw.saturating_sub(2));
    let dy0 = ((dst_pt.y0 * sy).floor().max(0.0) as u32).min(ih.saturating_sub(2));
    let dx1 = ((dst_pt.x1 * sx).ceil() as u32).clamp(dx0 + 2, iw);
    let dy1 = ((dst_pt.y1 * sy).ceil() as u32).clamp(dy0 + 2, ih);

    let pad = (scan_params.mask_dilation_px as u32 + 12).max(12);
    let cx0 = dx0.saturating_sub(pad);
    let cy0 = dy0.saturating_sub(pad);
    let cx1 = (dx1 + pad).min(iw);
    let cy1 = (dy1 + pad).min(ih);
    let padded_sub = rgb.view(cx0, cy0, cx1 - cx0, cy1 - cy0).to_image();
    let inner = (dx0 - cx0, dy0 - cy0, dx1 - cx0, dy1 - cy0);
    let repaired = inpaint_telea_patch(
        &padded_sub,
        inner,
        scan_params.mask_dilation_px,
        scan_params.protect_lines,
        scan_params.grain_seed ^ block_id.0,
    );
    let clean_bg = repaired
        .clean_rgb
        .view(inner.0, inner.1, (inner.2 - inner.0).max(1), (inner.3 - inner.1).max(1))
        .to_image();
    let (tw, th) = (clean_bg.width().clamp(8, 2048), clean_bg.height().clamp(8, 2048));
    let mut bg_png = Cursor::new(Vec::new());
    clean_bg
        .write_to(&mut bg_png, ImageFormat::Png)
        .map_err(|e| format!("编码干净底纹图失败: {e}"))?;

    Ok(FontSynthesisRequest {
        reference_crop_png: ref_png.into_inner(),
        clean_background_png: bg_png.into_inner(),
        source_text: if source_text.trim().is_empty() {
            target_text.to_string()
        } else {
            source_text
        },
        target_text: target_text.to_string(),
        target_width_px: tw,
        target_height_px: th,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use base64::Engine;
    use image::{ImageFormat, Rgba, RgbaImage};

    fn make_sample_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba(rgba));
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, ImageFormat::Png).unwrap();
        buf.into_inner()
    }

    fn spawn_one_shot_http_server(response_body_json: String) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut raw_req = Vec::new();
            let mut buf = [0u8; 4096];
            let mut expected_total = None;
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw_req.extend_from_slice(&buf[..n]);
                if expected_total.is_none() {
                    if let Some(hdr_end) = raw_req.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr_str = String::from_utf8_lossy(&raw_req[..hdr_end]);
                        let content_len = hdr_str
                            .lines()
                            .find_map(|l| {
                                let lower = l.to_ascii_lowercase();
                                lower
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        expected_total = Some(hdr_end + 4 + content_len);
                    }
                }
                if let Some(tot) = expected_total {
                    if raw_req.len() >= tot {
                        break;
                    }
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body_json.len(),
                response_body_json
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            String::from_utf8_lossy(&raw_req).to_string()
        });
        (url, handle)
    }

    #[test]
    fn test_local_http_openai_and_gemini_providers_roundtrip_over_loopback() {
        let png_in = make_sample_png(24, 12, [245, 244, 240, 255]);
        let png_out = make_sample_png(40, 16, [20, 65, 200, 255]);
        let out_b64 = base64::engine::general_purpose::STANDARD.encode(&png_out);

        let sample_req = FontSynthesisRequest {
            reference_crop_png: png_in.clone(),
            clean_background_png: png_in,
            source_text: "2024-01-01".into(),
            target_text: "2026-12-26".into(),
            target_width_px: 48,
            target_height_px: 20,
        };

        // 1. LocalHttp provider
        let (local_url, local_srv) =
            spawn_one_shot_http_server(format!(r#"{{"image_base64":"{out_b64}"}}"#));
        let local_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::LocalHttp,
            endpoint_url: format!("{local_url}/v1/synthesize-font"),
            api_key: String::new(),
            model_name: "fontdiffuser-local".into(),
            timeout_secs: 10,
            persist_api_key: false,
        };
        let local_res = synthesize_with_config(&local_cfg, &sample_req).unwrap();
        let captured_local = local_srv.join().unwrap();
        assert!(captured_local.contains("2026-12-26"));
        assert_eq!(local_res.rgba_width, 48);
        assert_eq!(local_res.rgba_height, 20);

        // 2. OpenAiCompatible provider
        let (oai_url, oai_srv) =
            spawn_one_shot_http_server(format!(r#"{{"data":[{{"b64_json":"{out_b64}"}}]}}"#));
        let oai_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::OpenAiCompatible,
            endpoint_url: format!("{oai_url}/v1"),
            api_key: "sk-test-openai-key".into(),
            model_name: "gpt-image-1".into(),
            timeout_secs: 10,
            persist_api_key: false,
        };
        let oai_res = synthesize_with_config(&oai_cfg, &sample_req).unwrap();
        let captured_oai = oai_srv.join().unwrap();
        assert!(captured_oai.to_ascii_lowercase().contains("authorization: bearer sk-test-openai-key"));
        assert_eq!(oai_res.rgba_width, 48);

        // 3. GeminiApi Interactions v1beta provider
        let (gem_url, gem_srv) = spawn_one_shot_http_server(format!(
            r#"{{"steps":[{{"type":"model_output","content":[{{"type":"image","mime_type":"image/png","data":"{out_b64}"}}]}}]}}"#
        ));
        let gem_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::GeminiApi,
            endpoint_url: gem_url,
            api_key: "AIza-test-gemini-key".into(),
            model_name: "gemini-nano-banana-2.1".into(),
            timeout_secs: 10,
            persist_api_key: false,
        };
        let gem_res = synthesize_with_config(&gem_cfg, &sample_req).unwrap();
        let captured_gem = gem_srv.join().unwrap();
        assert!(captured_gem.contains("/v1beta/interactions"));
        assert!(captured_gem.to_ascii_lowercase().contains("x-goog-api-key: aiza-test-gemini-key"));
        assert!(captured_gem.contains("gemini-nano-banana-2.1"));
        assert_eq!(gem_res.rgba_width, 48);
        assert_eq!(gem_res.rgba_height, 20);
    }
}
