# Scanned PDF Font Reproduction & Pluggable AI Synthesis Design

**Date:** 2026-12-26  
**Repository:** `D:\Projects\pdf-editor-rust`  
**Status:** Approved by user

## 1. Problem & Intent

When editing scanned PDFs (certificates, apostilles, contracts, legacy forms), `pdf-desktop` previously hardcoded `SimSun` for every OCR-recognized block. Real scanned documents use diverse typefaces (SimHei, FangSong, KaiTi, STZhongsong, Times New Roman, Arial, Courier New, Palatino, Georgia, or custom/uninstalled stamps and handwriting) and exhibit optical ink spread, horizontal scaling, and scanner MTF blur.

The user approved a two-tier architecture:
1. **Tier 1 (Default, 100% Offline Pure Rust, Zero Latency):**
   - Expand local system font discovery to cover Chinese & Western official/certificate/typewriter typefaces.
   - Visually reverse-match recognized OCR text against candidate local fonts by rendering candidate strips and scoring normalized stroke correlation + IoU, while automatically fitting `bold`, `italic`, `horiz_scale_pct`, `stroke_weight_delta`, and `scan_realism`.
   - Provide **Same-Page Authentic Character Reuse (`真字拼贴`)** that extracts clean single-character bitmaps from the current scanned page so modified dates, numbers, serial codes, and repeated characters can reuse 100% authentic scanned pixels.
2. **Tier 2 (On-Demand Pluggable AI Font Reproduction Interface — Local Model or External API):**
   - Provide a unified `FontSynthesisProvider` abstraction and persistent configuration UI supporting:
     - `Disabled` (default — 100% zero network calls)
     - `LocalHttp` (local GPU sidecar such as `FontDiffuser` on RTX 5070 or local Ollama multimodal endpoint on `127.0.0.1`)
     - `OpenAiCompatible` (custom `Base URL` + `API Key` + `Model`, default `gpt-image-2.5-sunburst` via `/v1/images/edits`)
     - `GeminiApi` (Google Gemini Interactions REST API `v1beta/interactions` with `gemini-nano-banana-2.1` / `gemini-nano-banana-3`)
   - Synthesized RGBA patches attach to `EditableBlock` inside revision history (full Undo/Redo support) and automatically clear back to live editable text if the user subsequently modifies the block's text.

## 2. Constraints & Non-Goals

- **Offline-first privacy invariant:** Zero network requests ever occur unless the user configures an AI provider and explicitly clicks **「AI 复现字体」**.
- **Pure-Rust binary portability:** No Python runtime, no OpenSSL DLLs, and no C++ sidecars required by `pdf-editor.exe` (HTTP/TLS uses OS-native SChannel on Windows / Security.framework on macOS via `ureq` + `native-tls`).
- **Undo & re-edit safety:** AI-synthesized patches never lock a block permanently; pressing `Ctrl+Z` or typing new characters seamlessly reverts to reflowable text.

## 3. Architecture Summary

### 3.1 Core Data Model (`pdf-core::document`)
- Extend `ScanRepairParams` with:
  - `stroke_weight_delta: f32` (`-0.6..=1.0`, default `0.0`)
  - `horiz_scale_pct: f32` (`80.0..=125.0`, default `100.0`)
  - `prefer_same_page_glyphs: bool` (default `false`)
- Add `SynthesizedScanPatch { for_plain_text: String, width: u32, height: u32, rgba_pixels: Arc<[u8]>, provider_label: String }` and `synthesized_patch: Option<SynthesizedScanPatch>` on `EditableBlock`.

### 3.2 Tier 1 Modules (`pdf-core::typography` & `pdf-core::scan`)
- `font_match.rs`: Expand Windows/macOS font discovery (STZhongsong, STFangsong, STKaiti, LiSu, Courier New, Georgia, Garamond, Palatino, Cambria, Tahoma, Verdana, plus bounded user font directory scan).
- `scan/font_fit.rs`: `fit_scanned_font_and_optics(catalog, crop, recognized_text, sample) -> ScannedFontFit` returning `(font_family, bold, italic, horiz_scale_pct, stroke_weight_delta, scan_realism, confidence)`.
- `scan/glyph_atlas.rs`: `PageGlyphAtlas::extract_from_page(source_page_rgb, page_w_pt, page_h_pt, blocks)` segmenting high-confidence single-line OCR crops into clean per-character RGBA templates; integrated into `composite.rs` when `prefer_same_page_glyphs` is enabled.
- `scan/composite.rs`: Apply `horiz_scale_pct`, continuous `stroke_weight_delta` morphological alpha shaping, same-page character template stamping, and `SynthesizedScanPatch` feathered compositing.

### 3.3 Tier 2 Module & UI (`pdf-desktop::ai_font_synth`, `floating_toolbar.rs`, `app.rs`, `platform.rs`)
- `ai_font_synth.rs`: `FontSynthesisProvider` trait + `LocalHttpFontProvider`, `OpenAiCompatibleFontProvider`, and `GeminiFontProvider` + feathered background-aware patch normalization.
- `platform.rs`: Persist `AiFontProviderConfig` in `UserPreferences` (`#[serde(default)]` backward-compatible with existing `preferences.json`; optional session-only API key toggle or persisted local preference).
- `floating_toolbar.rs` & `app.rs`:
  - `墨迹融合 ▾` adds sliders for `笔画粗细微调` (`stroke_weight_delta`), `字宽比例` (`horiz_scale_pct`), and checkbox `优先复用同页真字像素（适合改日期/编号）`.
  - Floating toolbar adds **「AI 复现字体」** button on scanned blocks (triggers background synthesis job or opens AI provider settings modal if unconfigured; top bar `⋯` menu also opens **「AI 字体复现接口设置…」**).
