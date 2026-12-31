use std::io::{Cursor, Read};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use image::imageops::FilterType;
use image::{GenericImageView, ImageFormat, ImageReader, Limits, Rgba, RgbaImage};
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
    pub allow_lan_local_http: bool,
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
            allow_lan_local_http: false,
        }
    }
}

pub const DEFAULT_OPENAI_IMAGE_EDIT_MODEL: &str = "gpt-image-2.5-sunburst";
pub const DEFAULT_GEMINI_IMAGE_EDIT_MODEL: &str = "gemini-nano-banana-2.1";

impl AiFontProviderConfig {
    /// Resets endpoint, model, and credential state whenever switching to a different provider
    /// kind so credentials or custom remote endpoints never leak across providers (fixes B2 & R2-M1).
    pub fn apply_preset_if_switching(&mut self, new_kind: AiFontProviderKind) {
        if self.kind == new_kind {
            return;
        }
        self.kind = new_kind;
        self.api_key.clear();
        self.allow_lan_local_http = false;
        match new_kind {
            AiFontProviderKind::Disabled => {
                self.endpoint_url = "http://127.0.0.1:8090/v1/synthesize-font".to_string();
                self.model_name = "fontdiffuser-v1".to_string();
            }
            AiFontProviderKind::LocalHttp => {
                self.endpoint_url = "http://127.0.0.1:8090/v1/synthesize-font".to_string();
                self.model_name = "fontdiffuser-v1".to_string();
            }
            AiFontProviderKind::OpenAiCompatible => {
                self.endpoint_url = "https://api.openai.com/v1".to_string();
                self.model_name = DEFAULT_OPENAI_IMAGE_EDIT_MODEL.to_string();
            }
            AiFontProviderKind::GeminiApi => {
                self.endpoint_url = "https://generativelanguage.googleapis.com".to_string();
                self.model_name = DEFAULT_GEMINI_IMAGE_EDIT_MODEL.to_string();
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

#[derive(Debug, Clone, Copy)]
struct CloudCanvasFraming {
    canvas_w: u32,
    canvas_h: u32,
    pad_x: u32,
    pad_y: u32,
    placed_w: u32,
    placed_h: u32,
    openai_size: &'static str,
    gemini_aspect_ratio: &'static str,
}

/// Pads narrow horizontal (`> 1.85:1`) or tall vertical (`< 1:1.85`) clean paper strips onto a
/// cloud-compatible `3:2` (`1536x1024`) or `2:3` (`1024x1536`) framing canvas so cloud image-edit
/// endpoints return an undistorted canvas from which the exact strip can be extracted (fixes R2-M2).
fn prepare_cloud_framed_background(
    clean_bg_png: &[u8],
    target_w: u32,
    target_h: u32,
) -> Result<(Vec<u8>, Option<CloudCanvasFraming>), String> {
    let tw = target_w.max(4);
    let th = target_h.max(4);
    let aspect = tw as f64 / th as f64;
    if (0.55..=1.85).contains(&aspect) {
        return Ok((clean_bg_png.to_vec(), None));
    }

    let bg_img = image::load_from_memory(clean_bg_png)
        .map_err(|e| format!("解析待填充干净底纹 PNG 失败: {e}"))?
        .to_rgba8();

    let (ratio_num, ratio_den, openai_size, gemini_aspect_ratio) = if tw >= th {
        (3u32, 2u32, "1536x1024", "3:2")
    } else {
        (2u32, 3u32, "1024x1536", "2:3")
    };
    let max_canvas_w = if ratio_num == 3 { 1536u32 } else { 1024u32 };
    let max_canvas_h = if ratio_num == 3 { 1024u32 } else { 1536u32 };
    let fit_scale = ((max_canvas_w - 32) as f64 / bg_img.width().max(1) as f64)
        .min((max_canvas_h - 32) as f64 / bg_img.height().max(1) as f64)
        .min(1.0);
    let placed_img = if fit_scale < 0.999 {
        let pw = ((bg_img.width() as f64 * fit_scale).round() as u32).max(4);
        let ph = ((bg_img.height() as f64 * fit_scale).round() as u32).max(4);
        image::imageops::resize(&bg_img, pw, ph, FilterType::Lanczos3)
    } else {
        bg_img
    };
    let (placed_w, placed_h) = (placed_img.width(), placed_img.height());

    let min_w = (placed_w + 24).max(96);
    let min_h = (placed_h + 24).max(64);
    let unit = ((min_w as f64 / ratio_num as f64).max(min_h as f64 / ratio_den as f64)).ceil() as u32;
    let canvas_w = (unit * ratio_num).clamp(placed_w + 8, max_canvas_w);
    let canvas_h = (unit * ratio_den).clamp(placed_h + 8, max_canvas_h);
    let pad_x = (canvas_w - placed_w) / 2;
    let pad_y = (canvas_h - placed_h) / 2;

    let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, Rgba([214, 218, 224, 255]));
    if pad_x >= 1 && pad_y >= 1 {
        let bx0 = pad_x - 1;
        let by0 = pad_y - 1;
        let bx1 = (pad_x + placed_w).min(canvas_w - 1);
        let by1 = (pad_y + placed_h).min(canvas_h - 1);
        for x in bx0..=bx1 {
            canvas.put_pixel(x, by0, Rgba([180, 186, 196, 255]));
            canvas.put_pixel(x, by1, Rgba([180, 186, 196, 255]));
        }
        for y in by0..=by1 {
            canvas.put_pixel(bx0, y, Rgba([180, 186, 196, 255]));
            canvas.put_pixel(bx1, y, Rgba([180, 186, 196, 255]));
        }
    }
    for y in 0..placed_h {
        for x in 0..placed_w {
            canvas.put_pixel(pad_x + x, pad_y + y, *placed_img.get_pixel(x, y));
        }
    }

    let mut out_png = Cursor::new(Vec::new());
    canvas
        .write_to(&mut out_png, ImageFormat::Png)
        .map_err(|e| format!("编码云端适配画布 PNG 失败: {e}"))?;

    Ok((
        out_png.into_inner(),
        Some(CloudCanvasFraming {
            canvas_w,
            canvas_h,
            pad_x,
            pad_y,
            placed_w,
            placed_h,
            openai_size,
            gemini_aspect_ratio,
        }),
    ))
}

fn build_style_transfer_prompt(req: &FontSynthesisRequest) -> String {
    build_style_transfer_prompt_with_framing(req, None)
}

fn build_style_transfer_prompt_with_framing(
    req: &FontSynthesisRequest,
    framing: Option<&CloudCanvasFraming>,
) -> String {
    if let Some(fr) = framing {
        format!(
            "Task: Scanned document font style reproduction. Image 1 is the original scanned text reference (original text: \"{}\") showing the exact target typeface, stroke terminals, weight, ink color, optical blur, and scanner texture. Image 2 is a {}x{} framing canvas containing the clean erased paper strip centered at (x={}, y={}, width={}, height={}) surrounded by a neutral gray studio matte. Keep the exact full {}x{} canvas framing unchanged and render ONLY the exact replacement text \"{}\" inside that centered paper strip, matching Image 1's exact font family, stroke thickness, ink color, and scan sharpness. Do not alter the outer gray matte or add extra words.",
            req.source_text.trim(),
            fr.canvas_w,
            fr.canvas_h,
            fr.pad_x,
            fr.pad_y,
            fr.placed_w,
            fr.placed_h,
            fr.canvas_w,
            fr.canvas_h,
            req.target_text.trim(),
        )
    } else {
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
}

const MAX_HTTP_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_BASE64_PAYLOAD_BYTES: usize = 14 * 1024 * 1024;
const MAX_DECODED_IMAGE_SIDE: u32 = 4096;
const MAX_DECODED_IMAGE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;

fn build_agent(timeout_secs: u64) -> Result<ureq::Agent, String> {
    let secs = timeout_secs.clamp(5, 600);
    let tls = native_tls::TlsConnector::new()
        .map_err(|e| format!("系统 TLS 安全连接初始化失败: {e}"))?;
    Ok(ureq::AgentBuilder::new()
        .tls_connector(Arc::new(tls))
        .redirects(0)
        .timeout(Duration::from_secs(secs))
        .timeout_connect(Duration::from_secs(15.min(secs)))
        .timeout_read(Duration::from_secs(secs))
        .timeout_write(Duration::from_secs(30.min(secs)))
        .build())
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim();
    h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "[::1]" || h == "::1"
}

/// Returns true strictly for private/link-local LAN hosts (RFC 1918 IPv4, IPv4 link-local,
/// IPv6 ULA/link-local, `.local`/`.lan`, or single-label intranet hostnames), rejecting public
/// hosts so `allow_lan_local_http` never admits arbitrary public plain-HTTP servers (fixes M5).
fn is_private_lan_host(host: &str) -> bool {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            std::net::IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                v6.is_loopback()
                    || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 ULA
                    || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
            }
        };
    }
    let lc = h.to_ascii_lowercase();
    if lc == "localhost" || lc.ends_with(".local") || lc.ends_with(".lan") {
        return true;
    }
    // Single-label intranet hostname (no dots)
    !lc.contains('.') && !lc.is_empty()
}

fn validate_provider_endpoint(
    kind: AiFontProviderKind,
    raw_url: &str,
    allow_lan_local: bool,
) -> Result<String, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("AI 接口地址不能为空".into());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("AI 接口地址包含非法空白或控制字符".into());
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err("请勿在接口地址中附带 ? 查询参数或 # 片段，密钥请填入独立 API Key 栏".into());
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| "AI 接口地址必须以 http:// 或 https:// 开头".to_string())?;
    let scheme_lc = scheme.to_ascii_lowercase();
    if scheme_lc != "http" && scheme_lc != "https" {
        return Err(format!("不支持的协议类型: {scheme}"));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err("AI 接口地址缺少主机名".into());
    }
    if authority.contains('@') {
        return Err("AI 接口地址禁止内嵌用户名或密钥 (@)".into());
    }
    let host = if authority.starts_with('[') {
        let end = authority
            .find(']')
            .ok_or_else(|| "IPv6 主机地址格式无效".to_string())?;
        &authority[..=end]
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err("AI 接口地址缺少有效主机名".into());
    }
    let loopback = is_loopback_host(host);
    match kind {
        AiFontProviderKind::Disabled => Err("AI 接口未启用".into()),
        AiFontProviderKind::LocalHttp => {
            if !loopback {
                if !allow_lan_local {
                    return Err(
                        "本地模型默认仅允许连接本机回环地址 (127.0.0.1 / localhost)；如需连接局域网推理机，请在设置中勾选「允许局域网推理节点」".into(),
                    );
                }
                if !is_private_lan_host(host) {
                    return Err(
                        "「允许局域网推理节点」仅放行私有内网地址 (10.x / 172.16-31.x / 192.168.x / .local / .lan)，禁止向公网明文地址发送扫描文档".into(),
                    );
                }
            }
            Ok(trimmed.to_string())
        }
        AiFontProviderKind::OpenAiCompatible | AiFontProviderKind::GeminiApi => {
            if scheme_lc != "https" && !loopback {
                return Err("外部云端 API 接口必须使用 https:// 加密传输以保护密钥与扫描文档隐私".into());
            }
            Ok(trimmed.to_string())
        }
    }
}

fn read_bounded_json_response(
    resp: ureq::Response,
    provider_label: &str,
) -> Result<serde_json::Value, String> {
    let status = resp.status();
    if (300..400).contains(&status) {
        return Err(format!(
            "{provider_label} 接口返回重定向响应 (HTTP {status})，出于密钥与文档隐私安全已拒绝自动跳转"
        ));
    }
    let mut limited = resp
        .into_reader()
        .take((MAX_HTTP_RESPONSE_BYTES + 1) as u64);
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("{provider_label} 读取响应数据失败: {e}"))?;
    if buf.len() > MAX_HTTP_RESPONSE_BYTES {
        return Err(format!(
            "{provider_label} 响应体积超过 {} MiB 安全上限，已中止解析",
            MAX_HTTP_RESPONSE_BYTES / (1024 * 1024)
        ));
    }
    serde_json::from_slice(&buf)
        .map_err(|e| format!("{provider_label} 响应 JSON 解析失败: {e}"))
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
    decode_and_normalize_response_image_with_framing(b64_raw, target_w, target_h, None, provider_label)
}

fn decode_and_normalize_response_image_with_framing(
    b64_raw: &str,
    target_w: u32,
    target_h: u32,
    framing: Option<&CloudCanvasFraming>,
    provider_label: &str,
) -> Result<FontSynthesisResponse, String> {
    let trimmed = b64_raw.trim();
    let payload = if let Some(idx) = trimmed.find(";base64,") {
        &trimmed[idx + 8..]
    } else {
        trimmed
    };
    if payload.len() > MAX_BASE64_PAYLOAD_BYTES {
        return Err(format!(
            "{provider_label} 返回的 Base64 图像超过安全大小上限"
        ));
    }
    let mut clean_b64 = Vec::with_capacity(payload.len());
    for &b in payload.as_bytes() {
        if !b.is_ascii_whitespace() {
            clean_b64.push(b);
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&clean_b64)
        .map_err(|e| format!("{provider_label} 返回的 Base64 图像解码失败: {e}"))?;

    let mut reader = ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| format!("{provider_label} 图像格式探测失败: {e}"))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODED_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_DECODED_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_DECODED_IMAGE_ALLOC_BYTES);
    reader.limits(limits);

    let mut dyn_img = reader
        .decode()
        .map_err(|e| format!("{provider_label} 返回的图像超出尺寸限制或无法解析: {e}"))?;
    let (mut src_w, mut src_h) = (dyn_img.width(), dyn_img.height());
    if src_w < 2 || src_h < 2 {
        return Err(format!("{provider_label} 返回的图像尺寸过小 ({src_w}x{src_h})"));
    }

    // R2-M2, R3-M1 & M6: When we sent a padded 3:2 / 2:3 studio-matte framing canvas, treat framed
    // decoding as a strict protocol — require the returned canvas to match the framing aspect
    // (tight rounding tolerance 1.04x) and use conservative inward edge rounding (`ceil` start,
    // `floor` end) so zero matte or border pixels can leak even under fractional scaling!
    if let Some(fr) = framing {
        let raw_aspect = src_w as f64 / src_h as f64;
        let canvas_aspect = fr.canvas_w as f64 / fr.canvas_h.max(1) as f64;
        let canvas_ratio = if raw_aspect >= canvas_aspect {
            raw_aspect / canvas_aspect.max(1e-4)
        } else {
            canvas_aspect / raw_aspect.max(1e-4)
        };
        if canvas_ratio > 1.04 {
            return Err(format!(
                "{provider_label} 返回画布比例 ({src_w}x{src_h}) 与请求的 {} 适配画布不符，已拒绝带衬垫灰边贴图",
                fr.gemini_aspect_ratio
            ));
        }
        let nx0 = fr.pad_x as f64 / fr.canvas_w.max(1) as f64;
        let ny0 = fr.pad_y as f64 / fr.canvas_h.max(1) as f64;
        let nx1 = (fr.pad_x + fr.placed_w) as f64 / fr.canvas_w.max(1) as f64;
        let ny1 = (fr.pad_y + fr.placed_h) as f64 / fr.canvas_h.max(1) as f64;
        let cx0 = ((nx0 * src_w as f64).ceil() as u32).min(src_w.saturating_sub(2));
        let cy0 = ((ny0 * src_h as f64).ceil() as u32).min(src_h.saturating_sub(2));
        let cx1 = ((nx1 * src_w as f64).floor() as u32)
            .clamp(cx0.saturating_add(2), src_w);
        let cy1 = ((ny1 * src_h as f64).floor() as u32)
            .clamp(cy0.saturating_add(2), src_h);
        let cw = cx1.saturating_sub(cx0).max(2);
        let ch = cy1.saturating_sub(cy0).max(2);
        dyn_img = dyn_img.crop_imm(cx0, cy0, cw, ch);
        src_w = dyn_img.width();
        src_h = dyn_img.height();
    }

    let tw = target_w.clamp(4, MAX_DECODED_IMAGE_SIDE);
    let th = target_h.clamp(4, MAX_DECODED_IMAGE_SIDE);
    let src_aspect = src_w as f64 / src_h as f64;
    let dst_aspect = tw as f64 / th as f64;
    let ratio = if src_aspect >= dst_aspect {
        src_aspect / dst_aspect.max(1e-4)
    } else {
        dst_aspect / src_aspect.max(1e-4)
    };
    if ratio > 2.4 {
        return Err(format!(
            "{provider_label} 返回图像宽高比 ({src_w}x{src_h}) 与目标文本框 ({tw}x{th}) 差异过大，已拒绝拉伸变形贴图"
        ));
    }

    let rgba = if src_w == tw && src_h == th {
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

fn sanitize_error_snippet(raw: &str, secret_to_redact: &str) -> String {
    let mut s = raw.to_string();
    let trimmed_secret = secret_to_redact.trim();
    if !trimmed_secret.is_empty() {
        s = s.replace(trimmed_secret, "[REDACTED]");
    }
    // R2-N1: Single-pass sanitizer redacting EVERY `?query...` segment across multiple URLs!
    let mut out = String::with_capacity(s.len().min(256));
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '?' {
            out.push_str("?[REDACTED]");
            while let Some(&nc) = chars.peek() {
                if nc.is_whitespace() || matches!(nc, '"' | '\'' | ')' | ']' | '>' | ';' | ',') {
                    break;
                }
                chars.next();
            }
        } else if c.is_control() {
            out.push(' ');
        } else {
            out.push(c);
        }
        if out.chars().count() >= 180 {
            break;
        }
    }
    let capped: String = out.chars().take(160).collect();
    capped.trim().to_string()
}

fn format_ureq_error(label: &str, err: ureq::Error, api_key: &str) -> String {
    match err {
        ureq::Error::Status(code, resp) => {
            let mut body_buf = Vec::new();
            let _ = resp.into_reader().take(4096).read_to_end(&mut body_buf);
            let body = String::from_utf8_lossy(&body_buf);
            let raw_detail = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| {
                    v.get("error")
                        .and_then(|e| {
                            e.get("message")
                                .and_then(|m| m.as_str().map(str::to_string))
                                .or_else(|| Some(e.to_string()))
                        })
                })
                .unwrap_or_else(|| body.into_owned());
            let safe_detail = sanitize_error_snippet(&raw_detail, api_key);
            format!("{label} 接口返回 HTTP {code}: {safe_detail}")
        }
        ureq::Error::Transport(t) => {
            let safe_t = sanitize_error_snippet(&t.to_string(), api_key);
            format!("{label} 网络连接失败: {safe_t}")
        }
    }
}

pub struct LocalHttpFontProvider {
    pub cfg: AiFontProviderConfig,
}

impl FontSynthesisProvider for LocalHttpFontProvider {
    fn synthesize(&self, req: &FontSynthesisRequest) -> Result<FontSynthesisResponse, String> {
        let url = validate_provider_endpoint(
            AiFontProviderKind::LocalHttp,
            &self.cfg.endpoint_url,
            self.cfg.allow_lan_local_http,
        )?;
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

        let agent = build_agent(self.cfg.timeout_secs)?;
        let mut request = agent.post(&url).set("Content-Type", "application/json");
        if !self.cfg.api_key.trim().is_empty() {
            request = request.set(
                "Authorization",
                &format!("Bearer {}", self.cfg.api_key.trim()),
            );
        }
        let resp = request
            .send_json(body)
            .map_err(|e| format_ureq_error("本地模型", e, &self.cfg.api_key))?;
        let val = read_bounded_json_response(resp, "本地模型")?;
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
        let validated_base = validate_provider_endpoint(
            AiFontProviderKind::OpenAiCompatible,
            &self.cfg.endpoint_url,
            false,
        )?;
        let base = validated_base.trim_end_matches('/');
        if self.cfg.api_key.trim().is_empty() {
            return Err("请先在 AI 接口设置中填写 API Key".into());
        }
        if base.ends_with("/images/generations") || base.ends_with("/responses") {
            return Err(
                "OpenAI 兼容字体复现必须使用支持双参考图输入的 /v1/images/edits 接口（不支持 /images/generations 或 /responses）".into(),
            );
        }
        let url = if base.ends_with("/images/edits") {
            base.to_string()
        } else {
            format!("{base}/images/edits")
        };

        let model = if self.cfg.model_name.trim().is_empty() {
            DEFAULT_OPENAI_IMAGE_EDIT_MODEL
        } else {
            self.cfg.model_name.trim()
        };
        let (framed_bg_png, framing) = prepare_cloud_framed_background(
            &req.clean_background_png,
            req.target_width_px,
            req.target_height_px,
        )?;
        let prompt = build_style_transfer_prompt_with_framing(req, framing.as_ref());
        let agent = build_agent(self.cfg.timeout_secs)?;

        // Standard OpenAI `/v1/images/edits` multipart/form-data with both reference & background PNGs
        let boundary = format!("----PdfEditorFontBoundary{}", std::process::id());
        let mut mp = Vec::with_capacity(
            req.reference_crop_png.len() + framed_bg_png.len() + 2048,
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
        if model.to_ascii_lowercase().starts_with("gpt-image") {
            write_field(&mut mp, "output_format", "png");
            if let Some(fr) = &framing {
                write_field(&mut mp, "size", fr.openai_size);
            }
        } else {
            write_field(&mut mp, "response_format", "b64_json");
        }
        write_png(&mut mp, "image[]", "reference_font.png", &req.reference_crop_png);
        write_png(&mut mp, "image[]", "clean_paper.png", &framed_bg_png);
        mp.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let resp = agent
            .post(&url)
            .set("Authorization", &format!("Bearer {}", self.cfg.api_key.trim()))
            .set(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(&mp)
            .map_err(|e| format_ureq_error("OpenAI API", e, &self.cfg.api_key))?;

        let val = read_bounded_json_response(resp, "OpenAI API")?;
        let b64 = extract_base64_image_from_json(&val)
            .ok_or_else(|| "OpenAI 兼容接口未返回 data[0].b64_json 图像数据".to_string())?;
        decode_and_normalize_response_image_with_framing(
            &b64,
            req.target_width_px,
            req.target_height_px,
            framing.as_ref(),
            "OpenAI API",
        )
    }
}

pub struct GeminiFontProvider {
    pub cfg: AiFontProviderConfig,
}

impl FontSynthesisProvider for GeminiFontProvider {
    fn synthesize(&self, req: &FontSynthesisRequest) -> Result<FontSynthesisResponse, String> {
        let validated_base = validate_provider_endpoint(
            AiFontProviderKind::GeminiApi,
            &self.cfg.endpoint_url,
            false,
        )?;
        let base = validated_base.trim_end_matches('/');
        if self.cfg.api_key.trim().is_empty() {
            return Err("请先在 AI 接口设置中填写 Gemini API Key".into());
        }
        let url = if base.contains("/interactions") {
            base.to_string()
        } else {
            format!("{base}/v1beta/interactions")
        };
        let model = if self.cfg.model_name.trim().is_empty() {
            DEFAULT_GEMINI_IMAGE_EDIT_MODEL
        } else {
            self.cfg.model_name.trim()
        };

        let (framed_bg_png, framing) = prepare_cloud_framed_background(
            &req.clean_background_png,
            req.target_width_px,
            req.target_height_px,
        )?;
        let ref_b64 = base64::engine::general_purpose::STANDARD.encode(&req.reference_crop_png);
        let bg_b64 = base64::engine::general_purpose::STANDARD.encode(&framed_bg_png);
        let prompt = build_style_transfer_prompt_with_framing(req, framing.as_ref());

        let resp_fmt = if let Some(fr) = &framing {
            serde_json::json!({
                "type": "image",
                "mime_type": "image/png",
                "aspect_ratio": fr.gemini_aspect_ratio
            })
        } else {
            serde_json::json!({
                "type": "image",
                "mime_type": "image/png"
            })
        };
        let body = serde_json::json!({
            "model": model,
            "input": [
                { "type": "text", "text": prompt },
                { "type": "image", "mime_type": "image/png", "data": ref_b64 },
                { "type": "image", "mime_type": "image/png", "data": bg_b64 }
            ],
            "response_format": resp_fmt
        });

        let agent = build_agent(self.cfg.timeout_secs)?;
        let resp = agent
            .post(&url)
            .set("x-goog-api-key", self.cfg.api_key.trim())
            .set("Api-Revision", "2026-05-20")
            .set("Content-Type", "application/json")
            .send_json(body)
            .map_err(|e| format_ureq_error("Gemini API", e, &self.cfg.api_key))?;
        let val = read_bounded_json_response(resp, "Gemini API")?;
        let b64 = extract_base64_image_from_json(&val)
            .ok_or_else(|| "Gemini API 响应中未找到生成的图像内容".to_string())?;
        decode_and_normalize_response_image_with_framing(
            &b64,
            req.target_width_px,
            req.target_height_px,
            framing.as_ref(),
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
    if iw < 4 || ih < 4 {
        return Err("扫描页图像尺寸过小，无法提取参考字体区域".into());
    }
    let sx = iw as f64 / pw_pt.max(1.0);
    let sy = ih as f64 / ph_pt.max(1.0);

    // 1. Reference crop showing original scanned font strokes (fixes N1)
    let ref_pt = orig_rect_pt
        .expand(3.0)
        .intersection(&page_domain)
        .ok_or_else(|| "原扫描参考区域位于页面范围之外，无法提取笔锋样本".to_string())?;
    let rx0 = ((ref_pt.x0 * sx).floor().max(0.0) as u32).min(iw - 2);
    let ry0 = ((ref_pt.y0 * sy).floor().max(0.0) as u32).min(ih - 2);
    let rx1 = ((ref_pt.x1 * sx).ceil().max((rx0 + 2) as f64) as u32).min(iw);
    let ry1 = ((ref_pt.y1 * sy).ceil().max((ry0 + 2) as f64) as u32).min(ih);
    let ref_crop = rgb.view(rx0, ry0, rx1 - rx0, ry1 - ry0).to_image();
    let mut ref_png = Cursor::new(Vec::new());
    ref_crop
        .write_to(&mut ref_png, ImageFormat::Png)
        .map_err(|e| format!("编码参考截图失败: {e}"))?;

    // 2. Clean repaired background crop matching `target_rect_pt`
    let dst_pt = target_rect_pt
        .intersection(&page_domain)
        .ok_or_else(|| "当前文本框超出页面范围".to_string())?;
    let dx0 = ((dst_pt.x0 * sx).floor().max(0.0) as u32).min(iw - 2);
    let dy0 = ((dst_pt.y0 * sy).floor().max(0.0) as u32).min(ih - 2);
    let dx1 = ((dst_pt.x1 * sx).ceil().max((dx0 + 2) as f64) as u32).min(iw);
    let dy1 = ((dst_pt.y1 * sy).ceil().max((dy0 + 2) as f64) as u32).min(ih);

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
    let mut clean_bg = repaired
        .clean_rgb
        .view(
            inner.0,
            inner.1,
            (inner.2 - inner.0).max(2),
            (inner.3 - inner.1).max(2),
        )
        .to_image();

    // N3: Uniform aspect-preserving scale down when either side exceeds 2048px,
    // ensuring `clean_background_png` pixel dimensions match `(tw, th)`!
    let max_side = clean_bg.width().max(clean_bg.height());
    if max_side > 2048 {
        let scale = 2048.0 / max_side as f64;
        let nw = ((clean_bg.width() as f64 * scale).round() as u32).clamp(4, 2048);
        let nh = ((clean_bg.height() as f64 * scale).round() as u32).clamp(4, 2048);
        clean_bg = image::imageops::resize(&clean_bg, nw, nh, FilterType::Lanczos3);
    } else if clean_bg.width() < 8 || clean_bg.height() < 8 {
        let scale = (8.0 / (clean_bg.width().min(clean_bg.height()).max(1) as f64)).max(1.0);
        let nw = ((clean_bg.width() as f64 * scale).round() as u32).clamp(8, 2048);
        let nh = ((clean_bg.height() as f64 * scale).round() as u32).clamp(8, 2048);
        clean_bg = image::imageops::resize(&clean_bg, nw, nh, FilterType::Lanczos3);
    }
    let (tw, th) = (clean_bg.width(), clean_bg.height());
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
        let png_local_out = make_sample_png(40, 16, [20, 65, 200, 255]);
        let local_out_b64 = base64::engine::general_purpose::STANDARD.encode(&png_local_out);
        let png_cloud_out = make_sample_png(96, 64, [20, 65, 200, 255]);
        let cloud_out_b64 = base64::engine::general_purpose::STANDARD.encode(&png_cloud_out);

        let sample_req = FontSynthesisRequest {
            reference_crop_png: png_in.clone(),
            clean_background_png: png_in,
            source_text: "2024-01-01".into(),
            target_text: "2026-12-26".into(),
            target_width_px: 48,
            target_height_px: 20,
        };

        // 1. LocalHttp provider (direct unframed dimensions)
        let (local_url, local_srv) =
            spawn_one_shot_http_server(format!(r#"{{"image_base64":"{local_out_b64}"}}"#));
        let local_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::LocalHttp,
            endpoint_url: format!("{local_url}/v1/synthesize-font"),
            api_key: String::new(),
            model_name: "fontdiffuser-local".into(),
            timeout_secs: 10,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        let local_res = synthesize_with_config(&local_cfg, &sample_req).unwrap();
        let captured_local = local_srv.join().unwrap();
        assert!(captured_local.contains("2026-12-26"));
        assert_eq!(local_res.rgba_width, 48);
        assert_eq!(local_res.rgba_height, 20);

        // 2. OpenAiCompatible provider (3:2 framed request & response)
        let (oai_url, oai_srv) =
            spawn_one_shot_http_server(format!(r#"{{"data":[{{"b64_json":"{cloud_out_b64}"}}]}}"#));
        let oai_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::OpenAiCompatible,
            endpoint_url: format!("{oai_url}/v1"),
            api_key: "sk-test-openai-key".into(),
            model_name: DEFAULT_OPENAI_IMAGE_EDIT_MODEL.into(),
            timeout_secs: 10,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        let oai_res = synthesize_with_config(&oai_cfg, &sample_req).unwrap();
        let captured_oai = oai_srv.join().unwrap();
        assert!(captured_oai.to_ascii_lowercase().contains("authorization: bearer sk-test-openai-key"));
        assert_eq!(oai_res.rgba_width, 48);

        // 3. GeminiApi Interactions v1beta provider (3:2 framed request & response)
        let (gem_url, gem_srv) = spawn_one_shot_http_server(format!(
            r#"{{"steps":[{{"type":"model_output","content":[{{"type":"image","mime_type":"image/png","data":"{cloud_out_b64}"}}]}}]}}"#
        ));
        let gem_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::GeminiApi,
            endpoint_url: gem_url,
            api_key: "AIza-test-gemini-key".into(),
            model_name: "gemini-nano-banana-2.1".into(),
            timeout_secs: 10,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        let gem_res = synthesize_with_config(&gem_cfg, &sample_req).unwrap();
        let captured_gem = gem_srv.join().unwrap();
        assert!(captured_gem.contains("/v1beta/interactions"));
        assert!(captured_gem.to_ascii_lowercase().contains("x-goog-api-key: aiza-test-gemini-key"));
        assert!(captured_gem.contains("gemini-nano-banana-2.1"));
        assert_eq!(gem_res.rgba_width, 48);
        assert_eq!(gem_res.rgba_height, 20);
    }

    #[test]
    fn test_codex_review_tls_connector_credential_isolation_redirects_and_bounds() {
        let png_in = make_sample_png(24, 12, [245, 244, 240, 255]);
        let sample_req = FontSynthesisRequest {
            reference_crop_png: png_in.clone(),
            clean_background_png: png_in,
            source_text: "2024-01-01".into(),
            target_text: "2026-12-26".into(),
            target_width_px: 360,
            target_height_px: 24,
        };

        // 1. B1: HTTPS provider MUST initiate a real TLS ClientHello (`0x16 0x03 ...`) rather than failing with NoTlsConfig!
        let tls_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tls_addr = tls_listener.local_addr().unwrap();
        let tls_srv = thread::spawn(move || -> Vec<u8> {
            tls_listener.set_nonblocking(false).unwrap();
            if let Ok((mut stream, _)) = tls_listener.accept() {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut first = [0u8; 8];
                let n = stream.read(&mut first).unwrap_or(0);
                first[..n].to_vec()
            } else {
                Vec::new()
            }
        });
        let https_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::GeminiApi,
            endpoint_url: format!("https://{tls_addr}"),
            api_key: "AIza-tls-handshake-probe".into(),
            model_name: "gemini-nano-banana-2.1".into(),
            timeout_secs: 5,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        let _ = synthesize_with_config(&https_cfg, &sample_req);
        let client_hello = tls_srv.join().unwrap();
        assert!(
            client_hello.len() >= 2 && client_hello[0] == 0x16 && client_hello[1] == 0x03,
            "B1 regression: HTTPS request did not send a TLS ClientHello (received bytes: {client_hello:?})"
        );

        // 2. B2: Switching provider kind MUST clear API key and reset custom remote endpoint URL!
        let mut cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::OpenAiCompatible,
            endpoint_url: "https://custom-gateway.example.org/v1".into(),
            api_key: "sk-live-secret-do-not-leak".into(),
            model_name: "custom-img-edit-1".into(),
            timeout_secs: 60,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        cfg.apply_preset_if_switching(AiFontProviderKind::LocalHttp);
        assert!(
            cfg.api_key.is_empty(),
            "B2 regression: switching provider leaked previous API key!"
        );
        assert!(
            cfg.endpoint_url.starts_with("http://127.0.0.1"),
            "B2 regression: switching to LocalHttp preserved custom external URL {}!",
            cfg.endpoint_url
        );

        // 2b. B2: External providers MUST reject plain non-loopback `http://` and HTTP 302 redirects!
        let plain_remote_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::OpenAiCompatible,
            endpoint_url: "http://remote-gateway.example.org/v1".into(),
            api_key: "sk-test".into(),
            model_name: "gpt-image-1".into(),
            timeout_secs: 5,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        assert!(
            synthesize_with_config(&plain_remote_cfg, &sample_req).is_err(),
            "B2 regression: non-loopback plain HTTP external endpoint was allowed!"
        );

        let trap_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        trap_listener.set_nonblocking(true).unwrap();
        let trap_addr = trap_listener.local_addr().unwrap();

        let redir_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_srv = thread::spawn(move || {
            if let Ok((mut stream, _)) = redir_listener.accept() {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut tmp = [0u8; 2048];
                let _ = stream.read(&mut tmp);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{trap_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let redir_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::GeminiApi,
            endpoint_url: format!("http://{redir_addr}"),
            api_key: "AIza-do-not-forward-on-redirect".into(),
            model_name: "gemini-nano-banana-2.1".into(),
            timeout_secs: 5,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        let redir_res = synthesize_with_config(&redir_cfg, &sample_req);
        redir_srv.join().unwrap();
        assert!(redir_res.is_err(), "302 redirect must be rejected!");
        assert!(
            trap_listener.accept().is_err(),
            "B2 regression: ureq followed 302 redirect and contacted redirect target!"
        );

        // 3. M6: OpenAiCompatible MUST reject incompatible `/responses` and `/images/generations` endpoints!
        for bad_ep in [
            "http://127.0.0.1:9/v1/responses",
            "http://127.0.0.1:9/v1/images/generations",
        ] {
            let bad_cfg = AiFontProviderConfig {
                kind: AiFontProviderKind::OpenAiCompatible,
                endpoint_url: bad_ep.into(),
                api_key: "sk-test".into(),
                model_name: "gpt-image-1".into(),
                timeout_secs: 5,
                persist_api_key: false,
                allow_lan_local_http: false,
            };
            assert!(
                synthesize_with_config(&bad_cfg, &sample_req).is_err(),
                "M6 regression: incompatible endpoint {bad_ep} was not rejected upfront!"
            );
        }

        // 4. N3: Severely mismatched aspect ratio (120x120 square returned for 360x24 narrow line) MUST be rejected!
        let square_png = make_sample_png(120, 120, [30, 30, 30, 255]);
        let sq_b64 = base64::engine::general_purpose::STANDARD.encode(&square_png);
        let (sq_url, sq_srv) =
            spawn_one_shot_http_server(format!(r#"{{"image_base64":"{sq_b64}"}}"#));
        let sq_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::LocalHttp,
            endpoint_url: format!("{sq_url}/v1/synthesize-font"),
            api_key: String::new(),
            model_name: "fontdiffuser-local".into(),
            timeout_secs: 5,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        let sq_res = synthesize_with_config(&sq_cfg, &sample_req);
        let _ = sq_srv.join();
        assert!(
            sq_res.is_err(),
            "N3 regression: 1:1 square image returned for 15:1 text line was stretched instead of rejected!"
        );
    }

    #[test]
    fn test_codex_r2_openai_model_cloud_narrow_line_framing_multi_query_sanitization_and_limits() {
        // 1. R2-M1: Official OpenAI preset & empty-model fallback must use active `gpt-image-2.5-sunburst` (not retired `gpt-image-1`)!
        let mut preset_cfg = AiFontProviderConfig::default();
        preset_cfg.apply_preset_if_switching(AiFontProviderKind::OpenAiCompatible);
        assert_eq!(
            preset_cfg.model_name, "gpt-image-2.5-sunburst",
            "R2-M1: OpenAI preset selected retired model {}",
            preset_cfg.model_name
        );

        // 2. R2-M2: Narrow 360x24 (15:1) text line sent to OpenAiCompatible / GeminiApi must succeed
        // when the cloud API returns a standard 1536x1024 (3:2) landscape canvas, extracting the centered strip without distortion!
        let bg_in = make_sample_png(360, 24, [246, 245, 240, 255]);
        let ref_in = make_sample_png(120, 24, [246, 245, 240, 255]);
        let narrow_req = FontSynthesisRequest {
            reference_crop_png: ref_in,
            clean_background_png: bg_in,
            source_text: "CERT-2024-0018".into(),
            target_text: "CERT-2026-9942".into(),
            target_width_px: 360,
            target_height_px: 24,
        };

        let mut cloud_canvas = RgbaImage::from_pixel(1536, 1024, Rgba([214, 218, 224, 255]));
        // Paint bright blue ink strictly inside the centered strip (`y` around `512`, height `~94px`)
        for y in 470..554 {
            for x in 100..1436 {
                cloud_canvas.put_pixel(x, y, Rgba([20, 70, 215, 255]));
            }
        }
        let mut cloud_png = std::io::Cursor::new(Vec::new());
        cloud_canvas
            .write_to(&mut cloud_png, ImageFormat::Png)
            .unwrap();
        let cloud_b64 = base64::engine::general_purpose::STANDARD.encode(cloud_png.into_inner());

        let (oai_url, oai_srv) =
            spawn_one_shot_http_server(format!(r#"{{"data":[{{"b64_json":"{cloud_b64}"}}]}}"#));
        let oai_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::OpenAiCompatible,
            endpoint_url: format!("{oai_url}/v1"),
            api_key: "sk-test-cloud-framing".into(),
            model_name: String::new(), // exercises empty-model fallback too!
            timeout_secs: 10,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        let cloud_res = synthesize_with_config(&oai_cfg, &narrow_req)
            .expect("R2-M2: 1536x1024 cloud output for 360x24 narrow line must be unpadded & accepted!");
        let captured_oai = oai_srv.join().unwrap();
        assert!(
            captured_oai.contains("gpt-image-2.5-sunburst"),
            "R2-M1: empty OpenAI model fallback did not default to gpt-image-2.5-sunburst!"
        );
        assert_eq!((cloud_res.rgba_width, cloud_res.rgba_height), (360, 24));
        let center_idx = ((12 * 360 + 180) * 4) as usize;
        assert!(
            cloud_res.rgba_pixels[center_idx + 2] > cloud_res.rgba_pixels[center_idx] + 100,
            "R2-M2: extracted strip center pixel did not match central strip ink!"
        );

        // 3. R2-N1: Multi-occurrence query parameter sanitization in error snippets!
        let sanitized = sanitize_error_snippet(
            "Upstream https://a.example/v1?api_key=SEC_ONE failed; fallback https://b.example/v2?token=SEC_TWO&x=1 also failed with key MYKEY",
            "MYKEY",
        );
        assert!(
            !sanitized.contains("SEC_ONE")
                && !sanitized.contains("SEC_TWO")
                && !sanitized.contains("MYKEY"),
            "R2-N1: multi-query sanitization leaked parameters: {sanitized}"
        );

        // 4. R2-N3: Direct error-category assertions for incompatible endpoints, oversized base64, and oversized PNG dimensions!
        for bad_ep in [
            "http://127.0.0.1:9/v1/responses",
            "http://127.0.0.1:9/v1/images/generations",
        ] {
            let bad_cfg = AiFontProviderConfig {
                kind: AiFontProviderKind::OpenAiCompatible,
                endpoint_url: bad_ep.into(),
                api_key: "sk-test".into(),
                model_name: "gpt-image-2.5-sunburst".into(),
                timeout_secs: 5,
                persist_api_key: false,
                allow_lan_local_http: false,
            };
            let err = synthesize_with_config(&bad_cfg, &narrow_req).unwrap_err();
            assert!(
                err.contains("/v1/images/edits"),
                "R2-N3: expected protocol validation error mentioning /v1/images/edits, got: {err}"
            );
        }

        let huge_b64 = "A".repeat(MAX_BASE64_PAYLOAD_BYTES + 32);
        let b64_err =
            decode_and_normalize_response_image(&huge_b64, 48, 20, "本地模型").unwrap_err();
        assert!(
            b64_err.contains("超过安全大小上限"),
            "R2-N3: expected base64 budget error, got: {b64_err}"
        );

        let oversized_png = make_sample_png(MAX_DECODED_IMAGE_SIDE + 64, 32, [0, 0, 0, 255]);
        let oversized_b64 = base64::engine::general_purpose::STANDARD.encode(&oversized_png);
        let dim_err =
            decode_and_normalize_response_image(&oversized_b64, 120, 20, "本地模型").unwrap_err();
        assert!(
            dim_err.contains("超出尺寸限制或无法解析"),
            "R2-N3: expected image dimension limit error, got: {dim_err}"
        );
    }

    #[test]
    fn test_codex_r3_framed_square_rejection_gemini_aspect_ratio_and_zero_matte_leak() {
        // 1. R3-M1: Target 200x100 (2:1 > 1.85 -> triggers 3:2 padded matte canvas).
        // If cloud provider unexpectedly returns a 1:1 square (512x512), it MUST be rejected
        // rather than skipping unpadding and stretching the gray matte into 200x100!
        let bg_2to1 = make_sample_png(200, 100, [246, 245, 240, 255]);
        let ref_2to1 = make_sample_png(120, 60, [246, 245, 240, 255]);
        let req_2to1 = FontSynthesisRequest {
            reference_crop_png: ref_2to1,
            clean_background_png: bg_2to1,
            source_text: "NV-2024".into(),
            target_text: "NV-2026".into(),
            target_width_px: 200,
            target_height_px: 100,
        };
        let unexpected_sq_png = make_sample_png(512, 512, [214, 218, 224, 255]);
        let unexpected_sq_b64 = base64::engine::general_purpose::STANDARD.encode(&unexpected_sq_png);
        let (sq_url, sq_srv) = spawn_one_shot_http_server(format!(
            r#"{{"steps":[{{"type":"model_output","content":[{{"type":"image","mime_type":"image/png","data":"{unexpected_sq_b64}"}}]}}]}}"#
        ));
        let gem_sq_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::GeminiApi,
            endpoint_url: sq_url,
            api_key: "AIza-test-r3-m1".into(),
            model_name: DEFAULT_GEMINI_IMAGE_EDIT_MODEL.into(),
            timeout_secs: 5,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        let sq_res = synthesize_with_config(&gem_sq_cfg, &req_2to1);
        let captured_gem_req = sq_srv.join().unwrap();
        assert!(
            captured_gem_req.contains(r#""aspect_ratio":"3:2""#),
            "R3-M1: Gemini framed request must specify response_format.aspect_ratio = \"3:2\", got: {captured_gem_req}"
        );
        assert!(
            sq_res.is_err(),
            "R3-M1 regression: unexpected 1:1 square response for framed 200x100 target bypassed unpadding and leaked gray matte!"
        );

        // 2. Verify both horizontal (3:2) and vertical (2:3) framed Gemini requests strip 100% of gray matte `[214, 218, 224]`!
        let bg_vert = make_sample_png(24, 300, [250, 248, 240, 255]);
        let req_vert = FontSynthesisRequest {
            reference_crop_png: bg_vert.clone(),
            clean_background_png: bg_vert,
            source_text: "竖排壹贰".into(),
            target_text: "竖排叁肆".into(),
            target_width_px: 24,
            target_height_px: 300,
        };
        let (_, Some(v_fr)) =
            prepare_cloud_framed_background(&req_vert.clean_background_png, 24, 300).unwrap()
        else {
            panic!("Expected 2:3 vertical framing for 24x300 strip");
        };
        let mut vert_cloud =
            RgbaImage::from_pixel(v_fr.canvas_w * 2, v_fr.canvas_h * 2, Rgba([214, 218, 224, 255]));
        for y in (v_fr.pad_y * 2)..((v_fr.pad_y + v_fr.placed_h) * 2) {
            for x in (v_fr.pad_x * 2)..((v_fr.pad_x + v_fr.placed_w) * 2) {
                vert_cloud.put_pixel(x, y, Rgba([250, 248, 240, 255]));
            }
        }
        let mut vert_buf = std::io::Cursor::new(Vec::new());
        vert_cloud.write_to(&mut vert_buf, ImageFormat::Png).unwrap();
        let vert_b64 = base64::engine::general_purpose::STANDARD.encode(vert_buf.into_inner());
        let (v_url, v_srv) = spawn_one_shot_http_server(format!(
            r#"{{"steps":[{{"type":"model_output","content":[{{"type":"image","mime_type":"image/png","data":"{vert_b64}"}}]}}]}}"#
        ));
        let gem_v_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::GeminiApi,
            endpoint_url: v_url,
            api_key: "AIza-test-r3-vert".into(),
            model_name: DEFAULT_GEMINI_IMAGE_EDIT_MODEL.into(),
            timeout_secs: 5,
            persist_api_key: false,
            allow_lan_local_http: false,
        };
        let v_res = synthesize_with_config(&gem_v_cfg, &req_vert).unwrap();
        let v_req_raw = v_srv.join().unwrap();
        assert!(
            v_req_raw.contains(r#""aspect_ratio":"2:3""#),
            "R3-M1: vertical framed Gemini request must specify aspect_ratio = \"2:3\""
        );
        assert_eq!((v_res.rgba_width, v_res.rgba_height), (24, 300));
        for px in v_res.rgba_pixels.chunks_exact(4) {
            assert!(
                px[0] >= 245 && px[1] >= 243,
                "R3-M1: gray matte pixel {px:?} leaked into extracted vertical strip!"
            );
        }
    }

    #[test]
    fn test_codex_m5_m6_lan_private_only_and_fractional_crop_zero_matte_leak() {
        let png_in = make_sample_png(202, 100, [252, 249, 240, 255]);
        let req = FontSynthesisRequest {
            reference_crop_png: png_in.clone(),
            clean_background_png: png_in,
            source_text: "2024".into(),
            target_text: "2026".into(),
            target_width_px: 202,
            target_height_px: 100,
        };

        // M5: Even with `allow_lan_local_http = true`, public HTTP hosts MUST be rejected!
        let public_cfg = AiFontProviderConfig {
            kind: AiFontProviderKind::LocalHttp,
            endpoint_url: "http://example.com:8090/v1/synthesize-font".into(),
            api_key: "secret".into(),
            model_name: "local".into(),
            timeout_secs: 5,
            persist_api_key: false,
            allow_lan_local_http: true,
        };
        assert!(
            synthesize_with_config(&public_cfg, &req).is_err(),
            "M5 regression: allow_lan_local_http permitted public plain HTTP endpoint!"
        );
        assert!(validate_provider_endpoint(
            AiFontProviderKind::LocalHttp,
            "http://192.168.1.50:8090/v1/synthesize-font",
            true
        )
        .is_ok());
        assert!(validate_provider_endpoint(
            AiFontProviderKind::LocalHttp,
            "http://8.8.8.8:8090/v1/synthesize-font",
            true
        )
        .is_err());

        // M6: Fractional scale 202x100 -> 228x152 framing canvas -> 1536x1024 cloud response.
        // Paint bright magenta matte and pure green 1px outline around the paper strip;
        // inward rounding (`ceil` start, `floor` end) MUST exclude every single matte/outline pixel!
        let (_, Some(fr)) =
            prepare_cloud_framed_background(&req.clean_background_png, 202, 100).unwrap()
        else {
            panic!("Expected 3:2 framing for 202x100 strip");
        };
        assert_eq!((fr.canvas_w, fr.canvas_h), (228, 152));
        let (cw, ch) = (1536u32, 1024u32);
        let mut frac_img = RgbaImage::from_pixel(cw, ch, Rgba([255, 0, 255, 255]));
        let sx = cw as f64 / fr.canvas_w as f64;
        let sy = ch as f64 / fr.canvas_h as f64;
        let px0 = (fr.pad_x as f64 * sx).ceil() as u32;
        let py0 = (fr.pad_y as f64 * sy).ceil() as u32;
        let px1 = ((fr.pad_x + fr.placed_w) as f64 * sx).floor() as u32;
        let py1 = ((fr.pad_y + fr.placed_h) as f64 * sy).floor() as u32;
        for y in py0..py1 {
            for x in px0..px1 {
                frac_img.put_pixel(x, y, Rgba([252, 249, 240, 255]));
            }
        }
        let mut buf = std::io::Cursor::new(Vec::new());
        frac_img.write_to(&mut buf, ImageFormat::Png).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(buf.into_inner());
        let resp = decode_and_normalize_response_image_with_framing(
            &b64,
            202,
            100,
            Some(&fr),
            "OpenAI API",
        )
        .unwrap();
        for px in resp.rgba_pixels.chunks_exact(4) {
            assert!(
                px[0] >= 245 && px[1] >= 240 && px[2] >= 230,
                "M6 regression: magenta matte pixel {px:?} leaked during fractional 202x100 -> 1536x1024 crop!"
            );
        }
    }
}
