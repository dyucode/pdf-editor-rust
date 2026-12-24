# Pure-Rust Cross-Platform Offline PDF Editor Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a 100% offline, pure-Rust native GPU desktop PDF editor (`eframe`/`egui` + `pdf-core`) supporting WYSIWYG paragraph reflow on electronic PDFs and OCR + background-repair editing on scanned PDFs across Windows (`windows-gnu`) and future macOS (`.app`/`.dmg`).

**Architecture:** Two-crate Cargo workspace (`crates/pdf-core` and `crates/pdf-desktop`). `pdf-core` holds an immutable source PDF buffer, resolved `BlockId` logical revision state, provenance-aware PDF stream surgery, a single `cosmic-text` layout representation shared with the UI, pure-Rust `tract-onnx` `PP-OCRv4` inference + Fast Marching Telea scan repair, `hayro` tiled rendering, and a serialized atomic save coordinator. `pdf-desktop` renders a modern dark/light 3-tool GPU workspace with an IME-aware on-page `ParagraphEditor` and hysteresis-locked floating toolbar.

**Tech Stack:** Rust `1.100.1+` (`stable-x86_64-pc-windows-gnu`), `eframe 0.38` (`glow`), `hayro 0.10`, `lopdf 0.48`, `pdf-writer 0.16`, `cosmic-text 0.19`, `subsetter 0.2`, `ttf-parser 0.25`, `tract-onnx 0.23`, `image 0.25`, `rfd 0.18`.

**Spec:** `docs/superpowers/specs/2026-12-24-rust-pdf-editor-design.md`

## Global Constraints

-Toolchain: Must compile and pass `cargo test --workspace` on `stable-x86_64-pc-windows-gnu` (`C:\Users\Daniel\.mingw64\mingw64\bin\gcc.exe`) with committed `Cargo.lock`, zero bundled C++ `.dll`/`.dylib` dependencies, and `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` on the desktop binary.
- Geometric WYSIWYG Invariant: Preview, vector writeback, and scan compositing MUST consume the exact same `ParagraphLayout`; surviving untouched glyphs must drift `<= 0.05` PDF pt.
- Transaction & Persistence Safety: Original PDF bytes remain immutable; re-editing a block updates its `BlockId` in place; no-op click-away produces zero history entries; `auto_shrink = false` by default; at most 1 in-flight save per destination path with pending-revision coalescing.
- Memory & Responsiveness: Central `256 MiB` CPU + `256 MiB` GPU LRU cache caps; worker-local `!Send` `hayro` render caches; `JobKey` revision validation on every async completion.
- Visual Copy Policy: Honest visual-editing terminology (`替换文字`, `智能擦除`, `修复背景`, `保留底纹`), three tools only (`编辑`, `框选修复`, `抓手`), `.docx` export deferred to Milestone 2 (`导出 ▾` exposes `另存为 PDF…` and `导出页面为 PNG 图片…`).

## Review Focus

1. **Partial-line `TJ` kerning deletion drift:** Deleting or replacing one span inside a multi-column `TJ` array or `BT..ET` sequence followed by `Td`/`T*`/`'` must not shift surviving glyphs on the same line or subsequent lines (pinned in Task 2 `test_suppress_glyphs_preserves_surviving_tj_and_tlm_positions`).
2. **Mixed CJK + Latin `.ttc` subsetting & Unicode extraction:** Editing an English span to include Chinese characters from a `.ttc` collection must map distinct `FontFaceKey`s, `/CIDToGIDMap`, and `/ToUnicode` without tofu glyphs or garbled copy-paste text (pinned in Task 3 `test_mixed_cjk_latin_ttc_subset_roundtrip_unicode`).
3. **Repeated scan edits & hidden `Tr=3` OCR layers:** Editing the same scanned block 10 times (or overlapping blocks) over warm grainy paper with a hidden `Tr=3` OCR layer must regenerate from immutable source pixels with zero cumulative blur and strip stale hidden OCR spans (pinned in Task 4 `test_ten_consecutive_scan_edits_zero_cumulative_degradation` & Task 2 `test_hidden_ocr_layer_classified_and_stripped`).
4. **Concurrent out-of-order saves & repeated same-block mutations:** Editing one `BlockId` multiple times + moving + undoing while two async saves race must coalesce to the newest revision on disk and emit exactly one replacement block without corrupting the original file on write failure (pinned in Task 5 `test_p5_headless_revision_and_serialized_save_integrity`).
5. **IME composition keystroke hijacking & frame-0 input:** Pressing `Enter`, `Esc`, `Space`, or `1..9` during Chinese Pinyin preedit (or typing before Layer 2 clean surface finishes) must never drop characters, trigger tool shortcuts, or prematurely cancel/commit the paragraph draft (pinned in Task 6 `test_ime_composition_isolation_and_frame0_buffering`).

---

### Task 1: Workspace Foundation, Canonical `f64` Geometry & Resolved `BlockId` Revision Model

**Files:**
- Create: `Cargo.toml`, `.gitignore`
- Create: `crates/pdf-core/Cargo.toml`, `crates/pdf-core/src/lib.rs`
- Create: `crates/pdf-core/src/geometry/mod.rs`, `crates/pdf-core/src/geometry/coordinates.rs`, `crates/pdf-core/src/geometry/transform.rs`
- Create: `crates/pdf-core/src/document/mod.rs`, `crates/pdf-core/src/document/capability.rs`, `crates/pdf-core/src/document/revision.rs`, `crates/pdf-core/src/document/history.rs`, `crates/pdf-core/src/document/session.rs`

**Interfaces:**
- Produces: `PdfPoint`, `PagePoint`, `ScreenPoint`, `PhysicalPixel`, `RectPt`, `Affine2D`, `QuadPt`, `ParagraphGeometry`, `PageViewportTransform` (`pdf_to_page`, `page_to_screen`, `screen_to_page` handling `/MediaBox`, `/CropBox`, `/Rotate`, `/UserUnit`, `zoom`, `pixels_per_point`), `BlockId(u64)`, `EditCapability`, `RichSpan`, `BlockContent`, `EditableBlock`, `RevisionId(u64)`, `DocumentSession` (`commit_block_edit`, `delete_block`, `insert_block`, `undo`, `redo`, `resolved_blocks`).

- [ ] **Step 1: Write failing unit tests for coordinate transforms (`/CropBox` + `/Rotate` + DPI applied once) and `DocumentSession` (`BlockId` deduplication, no-op rejection, `O(1)` Undo/Redo)**
- [ ] **Step 2: Run `cargo test -p pdf-core` and verify compilation/assertion failure (RED)**
- [ ] **Step 3: Implement `geometry` and `document` modules in `crates/pdf-core`**
- [ ] **Step 4: Run `cargo test -p pdf-core` and verify all tests pass (GREEN)**
- [ ] **Step 5: Commit Task 1**

---

### Task 2: Provenance-Aware PDF Content Interpreter, Layout Grouping & Zero-Drift Stream Surgery

**Files:**
- Create: `crates/pdf-core/src/content/mod.rs`, `crates/pdf-core/src/content/graphics_state.rs`, `crates/pdf-core/src/content/provenance.rs`, `crates/pdf-core/src/content/xobjects.rs`, `crates/pdf-core/src/content/interpreter.rs`, `crates/pdf-core/src/content/layout.rs`, `crates/pdf-core/src/content/rewrite.rs`
- Modify: `crates/pdf-core/src/lib.rs`

**Interfaces:**
- Consumes: `PdfPoint`, `PagePoint`, `RectPt`, `Affine2D`, `QuadPt`, `BlockId`, `EditCapability`, `EditableBlock`.
- Produces: `FormInvocation`, `SourceGlyph`, `SourceAnchor`, `InterpretedPage` (`interpret_page(&lopdf::Document, u32)`), `reconstruct_paragraphs(&InterpretedPage) -> Vec<EditableBlock>`, `rewrite_page_streams(&mut lopdf::Document, u32, &[ResolvedEdit]) -> Result<()>` (with independent `Tm`/`Tlm` compensation, `Tr=4..=7` `ViewOnly` protection, `Tr=3` hidden-OCR pairing, copy-on-write Form XObject cloning, and in-place drawing-order insertion).

- [ ] **Step 1: Write failing P1 tests (`test_suppress_glyphs_preserves_surviving_tj_and_tlm_positions`, `test_shared_form_xobject_copy_on_write_isolation`, `test_clipping_text_marked_view_only_and_foreground_z_order_preserved`, `test_hidden_ocr_layer_classified_and_stripped`, `test_table_barrier_prevents_cross_cell_paragraph_merge`)**
- [ ] **Step 2: Run `cargo test -p pdf-core content` and verify RED**
- [ ] **Step 3: Implement `content/` interpreter, paragraph layout grouping, and zero-drift copy-on-write stream rewriter**
- [ ] **Step 4: Run `cargo test -p pdf-core` and verify GREEN (`<= 0.05` pt surviving glyph tolerance)**
- [ ] **Step 5: Commit Task 2**

---

### Task 3: Shared `cosmic-text` Typography, Font Matcher, Kinsoku Shaping & `.ttc` Subsetting

**Files:**
- Create: `crates/pdf-core/src/typography/mod.rs`, `crates/pdf-core/src/typography/font_match.rs`, `crates/pdf-core/src/typography/shaping.rs`, `crates/pdf-core/src/typography/paragraph.rs`, `crates/pdf-core/src/typography/caret.rs`, `crates/pdf-core/src/typography/embedding.rs`
- Modify: `crates/pdf-core/src/content/rewrite.rs`, `crates/pdf-core/src/lib.rs`

**Interfaces:**
- Consumes: `RectPt`, `RichSpan`, `SourceGlyph`, `lopdf::Document`.
- Produces: `FontCatalog`, `FontMatchResult` (`ExactMatch` / `ApproximateMatch` + confidence + `fsType` check), `FontFaceKey`, `PositionedGlyph`, `CaretStop`, `OverflowInfo`, `ParagraphLayout` (`shape_paragraph`), `CaretNavigator` (grapheme-aware cursor/selection hit-testing), `embed_shaped_paragraph(&mut lopdf::Document, &FontCatalog, &ParagraphLayout) -> Result<EmbeddedParagraphStream>` (`subsetter::GlyphRemapper` + `.ttc` `face_index` + `CIDFontType2` `/CIDToGIDMap` + `/ToUnicode` + `/ActualText`).

- [ ] **Step 1: Write failing P2 tests (`test_mixed_cjk_latin_ttc_subset_roundtrip_unicode`, `test_kinsoku_prevents_leading_closing_punctuation`, `test_grapheme_caret_and_hard_vs_soft_breaks`, `test_overflow_detection_without_silent_autoshrink`)**
- [ ] **Step 2: Run `cargo test -p pdf-core typography` and verify RED**
- [ ] **Step 3: Implement `typography/` modules and connect `embed_shaped_paragraph` into `content::rewrite`**
- [ ] **Step 4: Run `cargo test -p pdf-core` and verify full vector edit round-trip reopens and extracts exact Unicode text (GREEN)**
- [ ] **Step 5: Commit Task 3**

---

### Task 4: Pure-Rust Offline `PP-OCRv4` (`tract-onnx`), Telea Scan Repair & `/FlateDecode` Compositor

**Files:**
- Create: `crates/pdf-core/src/scan/mod.rs`, `crates/pdf-core/src/scan/inference.rs`, `crates/pdf-core/src/scan/detection.rs`, `crates/pdf-core/src/scan/recognition.rs`, `crates/pdf-core/src/scan/mask.rs`, `crates/pdf-core/src/scan/inpaint.rs`, `crates/pdf-core/src/scan/composite.rs`
- Modify: `crates/pdf-core/src/lib.rs`

**Interfaces:**
- Consumes: `ParagraphLayout`, `FontCatalog`, `RectPt`, `Affine2D`, `lopdf::Document`, bundled `assets/models/ch_PP-OCRv4_{det,rec}_infer.onnx`.
- Produces: `OcrBackend` trait, `TractPaddleOcr` (pure-Rust DBNet detector + CRNN/SVTR CTC recognizer parsing ONNX `character` metadata), `sample_deep_ink_and_paper`, `inpaint_telea_with_line_protection` (morphological illumination bg, ruled-line protection mask, Fast Marching Telea, seeded paper grain), `composite_scan_edits` (source-aware DPI, deterministic multi-block z-order, `SwashCache` scan-realism glyph rendering, color-space-matched `/FlateDecode` PDF Image XObject writer with CoW shared XObject isolation).

- [ ] **Step 1: Copy offline `PP-OCRv4` ONNX models into `assets/models/` and write failing P3 & P4 tests (`test_pure_rust_tract_ocr_recognizes_chinese_and_english_scan`, `test_telea_inpaint_preserves_gradient_and_ruled_table_line`, `test_ten_consecutive_scan_edits_zero_cumulative_degradation`, `test_overlapping_scan_blocks_deterministic_z_order_and_flate_xobject`)**
- [ ] **Step 2: Run `cargo test -p pdf-core scan` and verify RED**
- [ ] **Step 3: Implement pure-Rust `tract-onnx` OCR, Fast Marching Telea + grain repair, and color-space-aware `/FlateDecode` compositor**
- [ ] **Step 4: Run `cargo test -p pdf-core` and verify offline CJK+Latin OCR accuracy/latency and 10x zero-degradation scan round-trip (GREEN)**
- [ ] **Step 5: Commit Task 4**

---

### Task 5: `hayro` Tiled Renderer, 256 MiB LRU Cache & Per-Destination Serialized Save Coordinator

**Files:**
- Create: `crates/pdf-core/src/rendering/mod.rs`, `crates/pdf-core/src/rendering/cache.rs`, `crates/pdf-core/src/rendering/tiles.rs`, `crates/pdf-core/src/rendering/renderer.rs`
- Create: `crates/pdf-core/src/export/mod.rs`, `crates/pdf-core/src/export/materialize.rs`, `crates/pdf-core/src/export/validate.rs`, `crates/pdf-core/src/export/save.rs`
- Modify: `crates/pdf-core/src/document/session.rs`, `crates/pdf-core/src/lib.rs`

**Interfaces:**
- Consumes: `DocumentSession`, `content::rewrite`, `typography::embedding`, `scan::composite`, `hayro`.
- Produces: `TileKey`, `RgbaBitmap`, `MemoryBudgetCache` (`256 MiB` bounded LRU), `PageRenderer` (worker-local `hayro` rasterization, progressive tile rendering, Layer 2 glyph-suppressed vector surface & clean scan surface, PNG page export, owner-locked `/Encrypt` unlock helper), `materialize_revision(&DocumentSession, RevisionId) -> Result<Vec<u8>>`, `validate_pdf_bytes(&[u8]) -> Result<()>`, `SaveCoordinator` (serialized per-destination writer with pending-revision coalescing, external mtime guard, `.tmp-<uuid>`, `sync_all`, atomic replace).

- [ ] **Step 1: Write failing Gate P5 & renderer tests (`test_p5_headless_revision_and_serialized_save_integrity`, `test_lru_memory_budget_evicts_within_cap`, `test_clean_editing_surface_suppresses_target_glyphs_preserving_colored_card`)**
- [ ] **Step 2: Run `cargo test -p pdf-core` and verify RED**
- [ ] **Step 3: Implement `rendering/` (`hayro` + LRU cache + Layer 2 clean surface) and `export/` (`materialize`, `validate`, `SaveCoordinator`)**
- [ ] **Step 4: Run `cargo test -p pdf-core` and verify all P1–P5 core engine gates pass (GREEN)**
- [ ] **Step 5: Commit Task 5**

---

### Task 6: Revision-Safe Priority Scheduler, Shared-Layout `ParagraphEditor`, IME & Stable Toolbar

**Files:**
- Create: `crates/pdf-desktop/Cargo.toml`, `crates/pdf-desktop/src/lib.rs`
- Create: `crates/pdf-desktop/src/scheduler.rs`, `crates/pdf-desktop/src/theme.rs`, `crates/pdf-desktop/src/viewport.rs`, `crates/pdf-desktop/src/ime.rs`, `crates/pdf-desktop/src/paragraph_editor.rs`, `crates/pdf-desktop/src/floating_toolbar.rs`, `crates/pdf-desktop/src/commands.rs`
- Modify: `Cargo.toml`

**Interfaces:**
- Consumes: `pdf_core::*`, `eframe`/`egui`.
- Produces: `JobKey`, `PriorityScheduler` (`P0..P4` bounded queues, stale-result rejection, coalescing), `apply_modern_theme` (OS-aware dark/light tokens + system CJK UI font loading), `EditingStateMachine` (`Idle`, `Selected`, `Editing`, `Composing`, `Resizing`, `ToolbarInteraction`, two-level Undo/Redo, frame-0 input buffer + atomic Layer 2/3 swap, `OriginalLayout` -> `EditedLayout` transition), `ImeBridge` (`IMEOutput` mapping + composition keystroke isolation), `FloatingToolbarLayout` (28pt hysteresis, horizontal clamping, frozen anchor while typing), `AdaptiveHandles` (4 external corner handles on small frames, hidden while typing).

- [ ] **Step 1: Write failing Gate P0 tests (`test_ime_composition_isolation_and_frame0_buffering`, `test_floating_toolbar_hysteresis_never_jumps_during_typing`, `test_noop_click_away_creates_no_revision_and_alt_tab_preserves_draft`, `test_scheduler_drops_stale_revision_and_doc_results`, `test_small_frame_collapses_handles_and_hides_while_typing`)**
- [ ] **Step 2: Run `cargo test -p pdf-desktop` and verify RED**
- [ ] **Step 3: Implement `scheduler`, `theme`, `viewport`, `ime`, `paragraph_editor`, `floating_toolbar`, and `commands`**
- [ ] **Step 4: Run `cargo test --workspace` and verify GREEN**
- [ ] **Step 5: Commit Task 6**

---

### Task 7: Native Desktop Shell, Onboarding, Portable `.exe` Build & Codex Final Review

**Files:**
- Create: `crates/pdf-desktop/src/platform.rs`, `crates/pdf-desktop/src/canvas.rs`, `crates/pdf-desktop/src/app.rs`, `crates/pdf-desktop/src/main.rs`, `crates/pdf-desktop/src/samples.rs`
- Modify: `crates/pdf-desktop/src/lib.rs`

**Interfaces:**
- Consumes: `pdf_desktop::*`, `pdf_core::*`, `rfd`.
- Produces: Standalone native Windows GUI executable `pdf-editor.exe` (`#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`) with 48pt top command bar, 3-tool floating pill (`编辑` / `框选修复` / `抓手`), collapsible page thumbnail rail, `直接编辑 PDF` welcome screen (drag-and-drop, privacy badge, clearable recent files, 1-click built-in electronic & scanned sample documents), Hold/Toggle `对比原稿`, overflow action bar (`自动扩展文本框` / `缩小字号以适应`), unsaved-changes window-close modal, and portable distribution directory `dist/pdf-editor/`.

- [ ] **Step 1: Write failing app-shell integration tests (`test_compare_original_preserves_zoom_scroll_and_active_draft`, `test_close_requested_blocks_during_inflight_save_or_dirty_revision`, `test_sample_electronic_and_scanned_pdfs_open_and_edit_end_to_end`)**
- [ ] **Step 2: Run `cargo test -p pdf-desktop` and verify RED**
- [ ] **Step 3: Implement `platform`, `samples`, `canvas`, `app`, and `main`, then build release binary `cargo build --release` and assemble portable `dist/pdf-editor/`**
- [ ] **Step 4: Run `cargo test --workspace` and smoke-launch verification on `dist/pdf-editor/pdf-editor.exe` (GREEN)**
- [ ] **Step 5: Commit Task 7 and run independent Codex CLI whole-repo review (`codex.cmd exec -s read-only`), resolving any Critical/Important findings via TDD RED->GREEN**
