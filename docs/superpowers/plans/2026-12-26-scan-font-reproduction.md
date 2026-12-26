# Scanned PDF Font Reproduction & Pluggable AI Synthesis Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace hardcoded `SimSun` OCR typography with pure-Rust visual font/optics fitting and same-page authentic character reuse, plus a pluggable Local Model / OpenAI-compatible / Gemini API font synthesis interface.

**Architecture:** `pdf-core` gains expanded official/certificate font discovery, a pixel-correlation visual font & optical-parameter fitter (`scan::font_fit`), a same-page character bitmap atlas (`scan::glyph_atlas`), and `SynthesizedScanPatch` compositing on `EditableBlock`. `pdf-desktop` wires automatic font fitting into background `PageOcr`/`RegionOcr`, adds optical & glyph-reuse controls plus an **「AI 复现字体」** action to the floating toolbar, and implements `FontSynthesisProvider` (`LocalHttp`, `OpenAiCompatible`, `GeminiApi`) on a non-blocking worker thread with modal settings isolation.

**Tech Stack:** Pure Rust (`cosmic-text`, `ttf-parser`, `image`, `tract-onnx`, `eframe`/`egui 0.38`, `ureq` with OS-native TLS, `base64`, `serde_json`).

**Spec:** `docs/superpowers/specs/2026-12-26-scan-font-reproduction-design.md`

## Global Constraints

- 100% zero network traffic unless the user configures an AI provider and explicitly clicks「AI 复现字体」.
- Backward-compatible `preferences.json` deserialization via `#[serde(default)]`.
- Editing a block's plain text after an AI patch was applied automatically clears `synthesized_patch` back to `None` so live text reflow works without locking the block.
- All modal windows (including AI provider settings) obey `has_blocking_modal()` isolation and root panel layout rules (`R3-B1`).

## Review Focus

1. Old `preferences.json` without `ai_font_provider` must deserialize cleanly with `AiFontProviderKind::Disabled`.
2. Editing characters on a block that previously received a `SynthesizedScanPatch` must drop the stale bitmap patch and render the updated text.
3. `fit_scanned_font_and_optics` on empty, whitespace-only, or tiny (`< 4x4`) crops must return a safe fallback without divide-by-zero or panic.
4. Same-page character atlas must skip low-confidence or mismatched-segment lines so mis-segmented blobs never corrupt replacement text, falling back cleanly to shaped font glyphs for missing characters.
5. In-flight async AI synthesis completing after the user switched documents or further edited the target block must be discarded safely without overwriting newer state.

---

### Task 1: Core Data Model, Expanded Font Discovery & Visual Font/Optics Fitter (`pdf-core`)

**Files:**
- Modify: `crates/pdf-core/src/document/revision.rs`
- Modify: `crates/pdf-core/src/document/session.rs`
- Modify: `crates/pdf-core/src/document/mod.rs`
- Modify: `crates/pdf-core/src/typography/font_match.rs`
- Create: `crates/pdf-core/src/scan/font_fit.rs`
- Modify: `crates/pdf-core/src/scan/mod.rs`

**Interfaces:**
- Produces:
  - `ScanRepairParams { mask_dilation_px, scan_realism, protect_lines, grain_seed, stroke_weight_delta: f32, horiz_scale_pct: f32, prefer_same_page_glyphs: bool }`
  - `SynthesizedScanPatch { for_plain_text: String, width: u32, height: u32, rgba_pixels: Arc<[u8]>, provider_label: String }`
  - `EditableBlock.synthesized_patch: Option<SynthesizedScanPatch>`
  - `DocumentSession::commit_block_synthesized_patch(&mut self, id: BlockId, patch: Option<SynthesizedScanPatch>) -> Option<RevisionId>`
  - `fit_scanned_font_and_optics(catalog: &mut FontCatalog, crop: &RgbImage, recognized_text: &str, sample: &InkPaperSample) -> ScannedFontFit`

- [ ] **Step 1: Write failing tests** in `crates/pdf-core/src/scan/font_fit.rs` verifying:
  - Distinguishing scanned `SimHei` vs `SimSun` on Chinese text and `Courier New` / `Arial` vs `Times New Roman` on Latin text.
  - Heavy dilated strokes yield `stroke_weight_delta > 0.08` and blurred strokes yield higher `scan_realism` than sharp strokes.
  - Tiny/whitespace crops return safe defaults without panic.
  - `DocumentSession::commit_block_edit` changing plain text clears stale `synthesized_patch`.
- [ ] **Step 2: Run `cargo test --release -p pdf-core font_fit` to verify RED.**
- [ ] **Step 3: Implement model extensions, expanded font discovery, and `fit_scanned_font_and_optics`.**
- [ ] **Step 4: Run `cargo test --release -p pdf-core` to verify GREEN.**

---

### Task 2: Same-Page Authentic Character Atlas & Enhanced Scan Compositor (`pdf-core`)

**Files:**
- Create: `crates/pdf-core/src/scan/glyph_atlas.rs`
- Modify: `crates/pdf-core/src/scan/composite.rs`
- Modify: `crates/pdf-core/src/export/materialize.rs`
- Modify: `crates/pdf-core/src/scan/mod.rs`

**Interfaces:**
- Consumes: `ScanRepairParams`, `SynthesizedScanPatch`, `EditableBlock`
- Produces:
  - `PageGlyphAtlas::extract_from_page(source_rgb: &RgbImage, page_w_pt: f64, page_h_pt: f64, blocks: &[EditableBlock]) -> Self`
  - `rasterize_layout_with_optics(catalog, layout, dpi, params: &ScanRepairParams, max_side, atlas: Option<&PageGlyphAtlas>) -> ParagraphRaster`
  - Automatic compositing of `SynthesizedScanPatch` (with 4px cosine edge feathering when opaque) or `prefer_same_page_glyphs` character templates in `render_scan_edits_preview_from_source` and `composite_scan_edits_onto_page`.

- [ ] **Step 1: Write failing tests** in `crates/pdf-core/src/scan/glyph_atlas.rs` verifying:
  - Extracting digits `"2024-05-18"` from a scanned page and re-composing `"2025-08-14"` via `prefer_same_page_glyphs = true`, plus graceful font fallback for an unseen digit `'9'`.
  - Compositing a `SynthesizedScanPatch` onto a scanned PDF page and clearing it automatically when text changes.
- [ ] **Step 2: Run `cargo test --release -p pdf-core glyph_atlas` to verify RED.**
- [ ] **Step 3: Implement `PageGlyphAtlas`, optical `horiz_scale_pct` + `stroke_weight_delta` rasterization, and `SynthesizedScanPatch` compositing.**
- [ ] **Step 4: Run `cargo test --release -p pdf-core` to verify GREEN.**

---

### Task 3: Pluggable AI Font Synthesis Providers (`LocalHttp` / `OpenAiCompatible` / `GeminiApi`) & Desktop UI Integration (`pdf-desktop`)

**Files:**
- Modify: `crates/pdf-desktop/Cargo.toml`
- Create: `crates/pdf-desktop/src/ai_font_synth.rs`
- Modify: `crates/pdf-desktop/src/lib.rs`
- Modify: `crates/pdf-desktop/src/platform.rs`
- Modify: `crates/pdf-desktop/src/scheduler.rs`
- Modify: `crates/pdf-desktop/src/floating_toolbar.rs`
- Modify: `crates/pdf-desktop/src/paragraph_editor.rs`
- Modify: `crates/pdf-desktop/src/canvas.rs`
- Modify: `crates/pdf-desktop/src/app.rs`

**Interfaces:**
- Consumes: `fit_scanned_font_and_optics`, `SynthesizedScanPatch`, `rasterize_layout_with_optics`
- Produces:
  - `AiFontProviderKind`, `AiFontProviderConfig`, `FontSynthesisProvider` trait, `build_provider(&AiFontProviderConfig)`
  - `PageOcr` & `RegionOcr` wired to `fit_scanned_font_and_optics`
  - Floating toolbar controls (`笔画粗细`, `字宽比例`, `同页真字拼贴`, `AI 复现字体`) + modal settings window (`show_ai_settings_modal` included in `has_blocking_modal()`) + stale-completion guard.

- [ ] **Step 1: Write failing tests** in `crates/pdf-desktop/src/ai_font_synth.rs` and `app.rs` verifying:
  - Local loopback `TcpListener` mock server exercising `LocalHttpFontProvider`, `OpenAiCompatibleFontProvider`, and `GeminiFontProvider` request headers/JSON payloads and base64 PNG decoding.
  - Legacy `preferences.json` backward compatibility (`Disabled` by default).
  - `show_ai_settings_modal` engaging `has_blocking_modal()` without collapsing `CentralPanel`, and stale async AI synthesis result rejection when document/text changed.
- [ ] **Step 2: Run `cargo test --release -p pdf-desktop` to verify RED.**
- [ ] **Step 3: Implement `ai_font_synth.rs`, wire `fit_scanned_font_and_optics` in `scheduler.rs`, and add toolbar + settings UI in `app.rs`/`floating_toolbar.rs`/`paragraph_editor.rs`.**
- [ ] **Step 4: Run `cargo test --release --workspace` and `cargo build --release -p pdf-desktop --bin pdf-editor` to verify 100% GREEN (0 warnings).**
