# Pure-Rust Cross-Platform Offline PDF Editor — Consolidated Design Specification

- **Date:** 2026-12-24
- **Status:** Consolidated after 3-round architecture & UI/UX co-design review (Antigravity + Codex CLI)
- **Target Platforms:**
  - *Phase 1 Verified Target:* Windows x64 (`stable-x86_64-pc-windows-gnu` primary, `msvc` compatible; `rustc >= 1.100.1` with committed `Cargo.lock`)
  - *Phase 2 Cross-Platform Target:* macOS Apple Silicon / Intel (`aarch64-apple-darwin` / `x86_64-apple-darwin`, native `.app` / `.dmg` with dedicated macOS IME & Retina validation)
- **Architecture:** Route A — Native GPU Desktop App (`eframe` / `egui`) + Decoupled Rust Dual Engine (`pdf-core`)
- **Guiding Product Invariant:**
  > **What the user sees while typing must match the committed, saved, and reopened PDF in text content, font selection, line breaks, glyph sequence, drawing order, and paragraph geometry (≤ 0.05 PDF pt glyph/baseline tolerance across Adobe Acrobat, macOS Preview, and Chromium viewers, allowing normal renderer-specific antialiasing differences).**

---

## 1. Intent & Why

Build a **100% offline, standalone native desktop PDF editor** for personal daily use that opens as a native `.exe` (Windows) or `.app` (macOS) with zero browser tabs, zero WebView wrappers, and zero console windows (`#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`).

Core workflow philosophy: **`打开 PDF → 单击文字 → 直接修改 → 保存`**.
1. **Electronic (Vector) PDFs:** Edit existing body paragraphs directly on the page like Word—preserving untouched content semantics and geometry (and retaining original stream bytes wherever technically practical), matching system CJK/Western fonts with confidence scoring, reflowing lines via a single shared `cosmic-text` layout pipeline, and materializing subsetted vector fonts in original drawing order without shifting surviving glyphs or corrupting shared Form XObjects.
2. **Scanned (Image) & Hybrid PDFs:** Edit or erase rasterized text via bundled offline OCR (`PaddleOCR v4`), deep-core ink/paper sampling, structure-aware stroke-mask Telea background repair + deterministic paper grain synthesis, and color-space-consistent `/FlateDecode` image XObject compositing at source-aware resolution.

---

## 2. Goals, Non-Goals, Anti-Goals & Policies

### 2.1 Goals
- **Modern, Accessible Native Desktop UI:** OS-aware dark/light visual system, progressive HiDPI tiled page rendering, visible keyboard focus rings, accessible tooltip/screen-reader names on all icon buttons, high-contrast selection colors, non-color-only error/capability indicators, reduced-motion compliance, native file dialogs (`rfd`), drag-and-drop file loading, and cursor-anchored zoom.
- **Unified WYSIWYG Direct Editing:** Single default `编辑` tool—clicking editable text places a live caret directly on the page using **one shared `cosmic-text` layout representation (`ParagraphLayout`)** across interactive GPU preview, PDF vector writeback, and scan compositing.
- **Original-Layout Preservation Until Mutation:** Clicking into a paragraph and cancelling (or clicking away with zero edits) creates **no history entry** and leaves original PDF content untouched. Rich inline formatting spans (bold dates, colored amounts) and hard (`\n`) vs. inferred soft line wraps are preserved across edits.
- **First-Class CJK & Mixed-Script IME:** Accurate OS candidate tracking (`egui::IMEOutput`), inline underlined preedit composition, immediate frame-0 keystroke/IME buffering even while background clean-surface preparation is in flight, grapheme-aware caret movement/deletion, and strict shortcut isolation.
- **Resolved Logical Block & Revision Model:** Immutable original PDF bytes + stable `BlockId(u64)` state per `Revision`, providing `O(1)` revision-pointer Undo/Redo (with bounded async tile invalidation), repeatable zero-accumulation scan edits, Hold-to-Compare Original, and serialized crash-safe file saving.

### 2.2 Non-Goals (v1)
- Multi-page automatic pagination or pushing subsequent tables/images across page breaks (v1 flags overflow explicitly with 1-click frame expansion or opt-in font fitting; best-effort editable `.docx` export is isolated into **Milestone 2** after core PDF editing ships).
- Security/forensic redaction guarantees (v1 UI copy uses honest visual-editing terms: `替换文字`, `智能擦除`, `修复背景`, `保留底纹`, reserving forensic sanitization claims for a separately validated feature).
- AcroForm scripting, PKI digital signature generation (modifying a digitally signed PDF shows an explicit signature-invalidation warning before save), or cloud sync.

### 2.3 Anti-Goals (Failure Modes to Prevent)
- **Preview-to-Commit Layout Jumps:** Never use `egui::TextEdit`'s built-in `epaint` text wrapper for on-page document text while using `cosmic-text` for PDF output.
- **Opaque Rectangle Coverups or Double-Glyph Ghosting:** Never flash a flat solid-color box over colored table cells, gradients, or grainy paper, and never paint replacement glyphs on top of still-visible original glyphs.
- **Jumping Floating Toolbars or Surprise Focus-Loss Commits:** Never reposition the floating toolbar on every keystroke, and never commit via naive `response.lost_focus()` when opening font dropdowns, scrolling, or `Alt-Tab`bing.
- **Silent Font Shrinking:** Never silently reduce an 11.5pt contract paragraph to 8pt without explicit user opt-in (`auto_shrink = false` by default).
- **Corrupting Surviving PDF Content:** Never shift untouched text by naively deleting `Tj`/`TJ` operators, never place edited text above foreground watermarks/stamps by appending blindly to page end, and never mutate sibling invocations of shared Form/Image XObjects.

### 2.4 Persistence Semantics
- **Standard `.pdf` Save (v1 Primary):** Produces a portable, standards-compliant PDF. Vector replacement text remains selectable, searchable, and re-editable upon reopening; finalized scanned patches materialize into PDF raster XObjects (session undo history and pre-repair background pixels do not persist after closing the app unless an optional local project format is added in a later milestone, which is clearly noted when saving scanned edits).

### 2.5 Explicit Pure-Rust Dependency Policy
- *"Pure Rust"* governs all application and bundled library dependencies (standard OS system APIs/frameworks such as Win32/DirectX/OpenGL on Windows and Cocoa/Metal/CoreText on macOS are permitted).
- **Default Distribution — Strict Pure-Rust Stack:** UI (`eframe`/`egui`), PDF interpretation/rendering/writing (`hayro`, `lopdf`, `pdf-writer`), typography/subsetting (`cosmic-text`, `ttf-parser`, `subsetter`), image repair, and default OCR inference (`tract-onnx` / `rten` behind `trait OcrBackend`) are **100% pure Rust** with zero bundled third-party C++ `.dll`/`.dylib` binaries.
- **User-Gated Native Runtime Option:** Bundling precompiled C++ ONNX Runtime (`onnxruntime.dll` on Windows / `Contents/Frameworks/libonnxruntime.dylib` inside macOS `.app` via `ort::init_from` on an absolute app-controlled path) is **never auto-enabled by a latency threshold**; it remains an explicitly opt-in build/distribution option only if approved by the user after Spike P3 benchmarks. Missing OCR models never block electronic editing or manual marquee repair.

---

## 3. Reference Hardware, Frame Budgets & Memory Accounting

- **Reference Baseline Hardware:** 6-core x86_64 desktop CPU (e.g., Ryzen 5 5600 / Core i5-12400, 16 GB RAM, integrated or discrete GPU on Windows 10/11 GNU build) and Apple M1 16 GB RAM on macOS.
- **Startup & Frame Pacing Targets:**
  - First visible window frame `< 200 ms`, ready-for-input `< 250 ms` cold start (load essential UI CJK font face synchronously; index full OS document font catalog asynchronously in background).
  - Active typing CPU/GPU frame processing `< 8 ms` p95, sustaining `~16.67 ms` frame pacing at 60 Hz without full-page texture uploads (end-to-end input-to-display latency measured independently in P0).
- **Inclusive Memory Budget:** Central LRU allocator enforcing `256 MiB` CPU + `256 MiB` GPU caps across rendered page tiles, glyph atlases, GPU staging buffers, clean-surface caches, in-flight worker buffers, and source-aware scan patches.

---

## 4. Approaches Considered

1. **Route A (Selected): Pure-Rust Native GPU UI (`eframe` / `egui`) + Immutable-Source `pdf-core` Workspace**
   - *Why selected:* Zero WebView bloat, 1:1 WYSIWYG typography fidelity via shared `cosmic-text`, trivial single-toolchain Rust builds on `windows-gnu` and `macos-arm64`.
2. **Route B: Fork `TargetZero1/paperbat` (`Tauri 2` + `Leptos WASM`)** — Rejected due to WebView UI feel and `windows-gnu` friction.
3. **Route C: Native `egui` + C++ `PDFium` (`pdfium-render`)** — Rejected due to platform-specific C++ `.dll`/`.dylib` packaging/signing overhead and weaker glyph-provenance stream editing.

---

## 5. Modern UI & Desktop Interaction Specification

### 5.1 Visual Design System & Tokens
- **OS-Aware Dual Theme (Manual Override in `⋯` Menu):**
  - *Dark Theme:* Chrome `#12141A`, Elevated surface `#1A1D26`, Canvas backdrop `#0D0F14`, Hairline border `#282D3A`, Vector accent `#3B82F6`, Scan accent `#F59E0B`, Primary text `#F1F5F9`, Muted text `#94A3B8`.
  - *Light Theme:* Chrome `#F8FAFC`, Elevated surface `#FFFFFF`, Canvas backdrop `#E2E8F0`, Hairline border `#CBD5E1`, Primary text `#0F172A`, Muted text `#64748B`.
  - *Paper Presentation:* Document paper colors are always rendered faithfully in both dark and light themes with multi-layer soft elevation shadow + 1px physical-pixel-snapped edge stroke.
- **Locked Sizing & Motion Tokens:**
  - Main toolbar `48pt` height · Primary controls `32–36pt` height · Unified vector SVG icon set `16–18pt` · Base UI font `14pt` (`12–13pt` secondary, system `Microsoft YaHei UI` / `PingFang SC` dynamically resolved) · Toolbar radius `8–10pt` · Floating popover radius `10–12pt` · Minimum pointer hit target `30pt` · Hover transition `80–120 ms` · Popover transition `120–160 ms` (disabled when OS reduced-motion is active).
  - Narrow windows progressively collapse secondary top-bar actions into the `⋯` overflow menu; developer timings and engine overrides stay hidden inside progressive disclosure.

### 5.2 Workspace Hierarchy & Simplified 3-Tool Model
```text
┌──────────────────────────────────────────────────────────────────────────────┐
│  打开   保存   │  ↶  ↷        技术服务合同.pdf  •         对比原稿   导出 ▾  ⋯ │  <- 48pt Top Bar
├───────────┬──────────────────────────────────────────────────────────────────┤
│           │                                                                  │
│  页面   4 │                   [ 编辑 ]     [ 框选修复 ]     [ 抓手 ]         │  <- 3-Tool Floating Pill
│           │                                                                  │
│  ┌─────┐  │        ┌────────────────────────────────────────────────┐        │
│  │     │  │        │   ┌──────────────────────────────────────────┐ │        │
│  │     │  │        │   │ 宋体 · 已匹配 ▾ │ 11.5 ▾ │ B  I  ● │ ≡ ▾  ⋯ │ │        │  <- Stable Context Bar
│  └─────┘  │        │   └──────────────────────────────────────────┘ │        │
│     1     │        │                                                │        │
│           │        │   乙方负责为甲方定制开发双引擎本地 PDF 排版与   │        │
│  ┌─────┐  │        │   修订系统。项目总服务周期延长为二十四个月。│  │        │  <- Custom ParagraphEditor
│  ┌─────┐  │        │                                                │        │
│  │     │  │        └────────────────────────────────────────────────┘        │
│  └─────┘  │                                                                  │
│     2     │                                                                  │
├───────────┴──────────────────────────────────────────────────────────────────┤
│  第 1 / 4 页   电子文本 · 可编辑                       −  125%  +   适应页宽  │  <- 28pt Status Bar
└──────────────────────────────────────────────────────────────────────────────┘
```

- **Three Tools Only:**
  1. **`编辑` (Default):** Subtle hover highlight + I-beam cursor; single-click places caret directly; double-click selects word; triple-click selects paragraph; drag selects text; drag frame border/move-grip moves block; drag handles resize block with live reflow.
  2. **`框选修复`:** Drag marquee over any scan/hybrid area, missed text, or artifact for region OCR or clean background erasure.
  3. **`抓手`:** Explicit viewport panning (also accessible anytime outside typing via middle-mouse drag or holding `Space`).

### 5.3 Empty State & First-30-Seconds Onboarding
- **Welcome Screen:** Clean centered card with document illustration, heading `"直接编辑 PDF"`, subtitle `"修改文字、调整段落，或修复扫描文档"`, primary `[打开 PDF]` button, full-window drag-and-drop zone, local-privacy reassurance `"所有处理均在本机离线完成"`, and a toggleable/clearable `"最近打开的文件"` list.
- **First Document Open:** Renders first visible page tiles immediately before background pages; shows a one-time dismissible hint (`单击文字即可编辑 · 拖动边框可调整段落`); on scanned pages displays `"正在识别本页文字…"` in the status bar without blocking scrolling or manual `框选修复`; presents actionable recovery states for password-protected, digitally signed, corrupted, unsupported-font, or missing-model scenarios.

### 5.4 Shared-Layout Paragraph Editor, 3-Layer Canvas & Progressive HiDPI Tiles
1. **Progressive Multiresolution Tiled Rendering:**
   - Immediate zoom transforms existing GPU tile textures smoothly -> requests visible high-DPI tiles (`P1`) -> swaps completed tiles progressively -> prefetches neighboring tiles (`P3`).
2. **Shared `ParagraphLayout` (`cosmic-text` Single Source of Truth):**
   - `ParagraphLayout { lines, glyphs, clusters, carets, bounds, overflow }` drives GPU glyph-atlas preview, caret/selection hit-testing, `IMEOutput`, PDF `CIDFont` placement, and scanned glyph compositing.
   - **Original vs. Edited Layout Policy:** Before any content/style/resize mutation, caret placement maps onto original PDF glyph quads (`OriginalLayout`). Only on first actual edit does the block switch to `EditedLayout` (`cosmic-text` reflow). Font substitution status (`宋体 · 已匹配` vs. `近似字体：思源宋体 [更换]`) is disclosed immediately on selection.
3. **Three-Layer Non-Destructive Canvas & Immediate-Input Atomic Swap:**
   - *Layer 1:* Committed document tiles · *Layer 2:* Clean editing surface (`P0` glyph-suppressed vector tile or single-pass clean inpainted scan patch, pre-warmed on hover) · *Layer 3:* Interactive `ParagraphLayout` glyphs, selection, caret, IME preedit, and handles.
   - Clicking a paragraph creates the draft and acquires keyboard/IME focus on **frame 0**, buffering all early typing/IME events without loss. Original pixels stay visible (never double-painting replacement glyphs over un-suppressed source text) until Layer 2 finishes, at which point Layer 2 + Layer 3 swap onto screen **atomically in one frame**.
4. **Adaptive Handle Ergonomics:**
   - Visual handle size `6–8pt` with `14–18pt` invisible hit zones; small single-line frames reduce to **4 external corner handles + dedicated external move grip** so handles never block text selection; handles fade out temporarily while typing and reappear on pointer movement.

### 5.5 First-Class Chinese IME Contract
- Computes exact shaped caret & composition bounds through `PagePoint -> ScreenPoint` into `egui::IMEOutput { rect, cursor_rect }`, updating dynamically across scroll, zoom, Windows 100%–200% DPI scaling, macOS Retina, and cross-monitor DPI changes.
- Renders preedit string inline with composition underline, excluded from undo history until committed.
- **Shortcut Precedence During `Composing`:**
  - `Enter` confirms candidate (vs. newline in normal edit); `Esc` cancels active composition *only* (vs. cancelling paragraph draft in normal edit); `Space` and `1–9` select candidates; `Ctrl/Cmd + Enter` resolves composition before committing paragraph; single-letter shortcuts are disabled throughout editing/composing.
  - Grapheme-cluster boundaries govern caret movement, Backspace, and Delete across mixed CJK, Latin, numbers, and combining marks.

### 5.6 Stable Floating Toolbar, Transaction State Machine, Two-Level Undo & Overflow
- **Jitter-Free Floating Toolbar Placement:**
  1. Measure toolbar before placement when editing begins; prefer `12pt` above frame, then below, then docked beneath top bar; clamp horizontally within viewport.
  2. **Freeze toolbar position while typing or interacting with controls**; reposition only if obscured beyond a `28pt` hysteresis threshold.
  3. For scanned blocks, show `[扫描文字] 宋体 ▾ 11.5 ▾ │ 墨迹融合 ▾ │ 修复背景 │ ⋯` and display `"部分文字识别结果可能不准确，请核对"` when OCR confidence is low.
- **Explicit Editing Session State Machine (`Idle -> Selected -> Editing <-> Composing | Resizing | ToolbarInteraction -> Committed | Cancelled`):**
  - Paragraph, handles, floating toolbar, font dropdown, color popover, advanced settings, and child dialogs belong to **one editing session** (never use `response.lost_focus()` to commit; opening font dropdown preserves text selection; slider drags coalesce into one undo operation).
  - Click another paragraph -> commit current & enter next; click empty page -> commit; scroll, zoom, or `Alt-Tab` window deactivation -> **preserve draft**; `Esc` -> cancel composition, then cancel uncommitted draft; `Ctrl/Cmd + S` -> commit active draft and save resulting revision.
- **Two-Level Undo/Redo:**
  - *During active `Editing`:* Undoes typing bursts (~600 ms idle grouping), discrete IME commits, pastes, and formatting tweaks within the draft.
  - *After commit (`Idle`/`Selected`):* Undoes/redoes the entire paragraph edit transaction atomically via revision-pointer movement.
- **Explicit Overflow & Collision Handling (`auto_shrink = false` default):**
  - Overflowing text shows an amber bottom frame indicator + required extra height + collision warning if nearby blocks/tables sit below, offering `[自动扩展文本框]` and `[缩小字号以适应]` (bounded search down to `0.65x` floor), never silently clipping text on save/export.

### 5.7 Native Desktop Keyboard, Mouse & Compare-Original Ergonomics
- **Shortcuts (Win / macOS):** `Ctrl/Cmd+O` Open · `Ctrl/Cmd+S` Save · `Ctrl/Cmd+Shift+S` Save As · `Ctrl+Z` / `Cmd+Z` Undo · `Ctrl+Y` or `Ctrl/Cmd+Shift+Z` Redo · `Ctrl/Cmd+F` Find · `Ctrl/Cmd+Wheel` or Pinch Cursor-Anchored Zoom · `Ctrl/Cmd+0` 100% Size · `Ctrl/Cmd+Enter` Commit Edit · Hold `Space` (outside typing) or middle-mouse to pan. Ordinary wheel / two-finger trackpad scrolls vertically & horizontally; `Tab` remains reserved for standard focus/editing navigation.
- **Compare Original (`对比原稿` Hold/Toggle or `Alt + \` outside typing):** Preserves zoom, scroll, and uncommitted drafts; hides editing overlays temporarily with a clear `"原稿对比中"` indicator; never touches undo history; restores edited view immediately on release.

---

## 6. `pdf-core` Technical Architecture

```text
crates/
├── pdf-core/
│   ├── document/     (session.rs, revision.rs, history.rs, capability.rs)
│   ├── geometry/     (coordinates.rs, transform.rs)
│   ├── content/      (interpreter.rs, graphics_state.rs, provenance.rs, xobjects.rs, layout.rs, rewrite.rs)
│   ├── typography/   (font_match.rs, shaping.rs, paragraph.rs, caret.rs, embedding.rs)
│   ├── scan/         (inference.rs, detection.rs, recognition.rs, mask.rs, inpaint.rs, composite.rs)
│   ├── rendering/    (renderer.rs, tiles.rs, cache.rs)
│   └── export/       (materialize.rs, validate.rs, save.rs)
└── pdf-desktop/
    └── src/          (main.rs, app.rs, commands.rs, theme.rs, canvas.rs, viewport.rs,
                       paragraph_editor.rs, ime.rs, floating_toolbar.rs, scheduler.rs, platform.rs)
```

### 6.1 Canonical Coordinate System (`geometry/`)
- Typed `f64` coordinate spaces (`PdfPoint`, `PagePoint`, `ScreenPoint`, `PhysicalPixel`) with one invertible transform chain handling non-zero `/MediaBox`, `/CropBox`, `/Rotate` (`0°/90°/180°/270°`), `/UserUnit`, negative coordinates, nested Form `/Matrix`, zoom, and display `pixels_per_point` applied **exactly once**.
- Paragraph geometry uses `ParagraphGeometry { local_bounds: RectPt, local_to_page: Affine }` and transformed `Quad`s. v1 supports horizontal and orthogonally rotated paragraphs; skewed/curved/vertical paths classify as `ManualRegionOnly` or `ViewOnly`.

### 6.2 Logical Block Identities & Resolved Revision Model (`document/`)
- Each editable region has a stable `BlockId(u64)` -> `EditableBlock { id, source: SourceAnchor, current: BlockContent, geometry: ParagraphGeometry, spans: RichStyleSpans, version: u64 }` and per-region `EditCapability` (`NativeEditable`, `NativeEditableWithSubstitution`, `ScanEditable`, `ManualRegionOnly`, `ViewOnly`).
- Repeated edits/moves on the same paragraph (`A -> B -> C -> Move C`) update that `BlockId` in the new `Revision`: save-time materialization suppresses original `SourceAnchor` glyphs **once** and writes the final resolved `BlockContent` **once**.
- Overlapping scan `BlockId`s repair background from the immutable source image and composite final glyphs in deterministic z-order with mask ownership so re-editing one scan region never erases adjacent committed replacements.

### 6.3 Provenance-Aware Interpreter, `Tm`/`Tlm` Preservation, Copy-on-Write Forms & Layout (`content/`)
- **Interpreter & State:** Tracks `q/Q`, `cm`, `/ExtGState` (`gs` opacity, blend modes, soft masks), clipping paths, font encodings/writing modes, resource inheritance, recursive `Do` Form XObjects (with cycle & depth limits), and **tracks text matrix `Tm` and text-line matrix `Tlm` independently** across `BT`, `ET`, `Tf`, `Tz`, `Tc`, `Tw`, `TL`, `Tr`, `Ts`, `Tm`, `Td`, `TD`, `T*`, `Tj`, `TJ`, single-quote (`'`), and double-quote (`"`).
- **Zero-Drift Glyph Suppression:** `SourceGlyph` captures `(stream_id, invocation_path, operator_index, operand_index, source_bytes, font_ref, char_code, unicode, text_matrix, advance, quad)`. Removing selected glyphs reconstructs or compensates positioning by establishing the exact intended `Tlm` and restoring horizontal/vertical text displacement (`TJ` adjustments / reconstructed positioning sequences, verified against P1 fixtures) so surviving glyphs and subsequent `Td`/`TD`/`T*`/`'`/`"` lines experience **zero drift**.
- **Clipping, Hidden OCR & Drawing Order:**
  - Clipping text (`Tr` in `4..=7`) or unresolvable provenance/graphics states classify safely as `ViewOnly`.
  - Hidden OCR text (`Tr == 3` or zero-opacity text aligned over raster images) is linked to the scan region and removed/updated when the scan region is edited.
  - Copy-on-write clones affected Form XObjects, shared streams, and resource dictionaries along the specific `invocation_path` under fresh resource names.
  - Replacement vector content is materialized **in-place at the original `SourceAnchor` drawing-order slot**, preserving foreground stamps, watermarks, and overlapping artwork.
- **Paragraph Reconstruction Pipeline:** Decoded glyphs -> baseline clustering -> word/span reconstruction -> line assembly -> column & table-cell barrier detection (never merging across adjacent table cells) -> paragraph grouping + confidence score (with contextual `按行编辑` override).

### 6.4 Font Matching, Kinsoku Shaping & Multi-Face `.ttc` Embedding (`typography/`)
- **Confidence-Scored Font Matching:** Scores PostScript name, family/style/weight, character coverage, expected glyph advance correlation, and ascender/descender/ink bounds; checks `fsType` embedding permissions and supports redistributable fallback CJK fonts.
- **Kinsoku & Mixed-Script Rules:** Enforces CJK opening/closing punctuation rules, mixed CJK/Latin spacing, URLs/decimals, first-line indentation, hard vs. soft breaks, and bounded binary-search font fitting when user triggers `缩小字号以适应`.
- **Complete Per-Face Subsetting:** Preserves `(FontFaceKey { source_hash, face_index, variation }, original_gid, cluster_range)` from `cosmic-text`; builds an independent `subsetter::GlyphRemapper` per face and calls `subsetter::subset(raw_font_bytes, face_index, &remapper)` directly on `.ttf`/`.otf`/`.ttc` data; emits `CIDFontType2` (TrueType `glyf` with explicit `/CIDToGIDMap`) or `CIDFontType0` (supported CFF, with static instance resolution for variable fonts and safe fallback for `CFF2`/color emoji); generates `/W` widths, descriptors, `/ToUnicode` CMaps, and `/ActualText` for multi-codepoint ligatures/clusters.

### 6.5 Source-Aware Scan Repair & Color-Accurate PDF Compositing (`scan/`)
- Estimates effective source DPI from image XObject dimensions and placement CTM (preserving 150–600 DPI fidelity within memory caps without blind 300-DPI resampling, always regenerating from the immutable source image to prevent cumulative multi-edit degradation).
- Derives dynamic patch padding from stroke width, blur radius, and repair mask; estimates background complexity; generates protection masks for ruled table lines crossing characters; offers stroke-mask preview, adjustable mask dilation, and manual mask touch-up; runs pure-Rust Fast Marching (`Telea`) repair + deterministic seeded paper grain restoration.
- Handles `/DeviceRGB`, `/DeviceGray`, `/DeviceCMYK`, `/ICCBased` profiles, `/Mask`/`/SMask`, rotated/mirrored placements, multi-image page strips, and copy-on-write cloning of shared cross-page image XObjects, serializing proper PDF `/FlateDecode` Image XObject streams (never raw PNG file containers) with consistent preview-to-PDF color management.

### 6.6 Revision-Safe Priority Scheduler & Serialized Save Coordinator (`scheduler.rs` & `export/`)
- **Priority Worker Pool:** Bounded queues (`P0` active edit layout & clean surface -> `P1` visible page tiles -> `P2` visible layout/OCR -> `P3` neighbor prefetch -> `P4` thumbnails), `JobKey { document_id, revision, page_id, region_key, generation, kind }` validation, cooperative cancellation, latest-request coalescing, separate OCR concurrency limits, and worker-thread-local `!Send` `hayro::RenderCache`.
- **Per-Destination Serialized Save Coordinator:**
  - At most **one save in flight per canonical target file**; newer save requests during an active write coalesce into `pending_revision = Some(latest)` and execute strictly after the in-flight write finishes, preventing older revisions from overwriting newer ones.
  - Checks external file modifications before replacement -> writes to unique sibling `.tmp-<uuid>` -> validates materialized PDF via `lopdf` + `hayro` -> flushes (`File::sync_all()`) -> atomically replaces target -> marks clean only if `current_revision == saved_revision`. Preserves original file on disk-full/permission errors and prompts `保存 / 不保存 / 取消` on window close when dirty or saving.

---

## 7. Mandatory Pre-Implementation Feasibility Gates (P0–P5)

Implementation begins by passing six vertical verification prototypes before full application chrome or Milestone 2 `.docx` export:

| Gate | Mandatory Verification Scope & Fixtures | Objective Pass Criterion |
|---|---|---|
| **P0 — Shared Editor & IME** | Custom `ParagraphEditor`, frame-0 typing before Layer 2 ready, no-op click-away, mixed rich spans, Microsoft/Sogou Pinyin IME across zoom & 100%–200% DPI | Zero commit line-jump, zero double-glyph ghosting, `< 8 ms` p95 frame time, zero lost/duplicated IME preedit |
| **P1 — PDF Surgery** | Mixed `TJ`, `Tm` + `T*`/`Td`/`'`, `Tr=7` clipping (`ViewOnly`), nested shared Forms, rotated pages, foreground watermarks | ≤ 0.05 pt surviving glyph stability; foreground z-order & sibling Form invocations unchanged |
| **P2 — Font `.ttc` Round-Trip** | `.ttc` collections, mixed-weight CJK + Latin fallback, hard vs. soft breaks, `GlyphRemapper` + `/CIDToGIDMap` + `/ToUnicode` + `/ActualText` | Geometric match (≤ 0.05 pt) & clean copy/search in Acrobat, Edge, and Preview; reopens as editable |
| **P3 — Pure-Rust Offline OCR** | Bundled `PP-OCRv4` det+rec under pure-Rust `tract-onnx`/`rten` on clean Windows GNU (network disabled) against 10-page CJK/English scan corpus | Documented det IoU/recall, rec CER (`< 3%` on clean 200+ DPI prints), first-region `< 350 ms` & progressive page responsiveness with zero native C++ DLLs |
| **P4 — Source-Aware Scan Repair** | Overlapping scan edits, grayscale/ICC scans, rotated image XObjects, warm paper grain + table lines, save & reopen | Zero color/boundary seam and zero cumulative background degradation across 10 consecutive edits |
| **P5 — Headless Revision & Save** | Automated CLI test: 10x same-block edit + 2x move + 3x undo + concurrent saves + out-of-order worker completions + simulated disk-full/permission error | Exact single intended replacement materialized; newer revision never overwritten; original survives I/O failures |

---

## 8. Release Acceptance Criteria

1. **Interactive Frame Budget:** `< 8 ms` p95 frame processing during typing (`~16.67 ms` 60 Hz pacing) and lossless frame-0 input during clean-surface preparation.
2. **Geometric WYSIWYG Fidelity:** Identical text, fonts, line breaks, glyph order, drawing order, and ≤ 0.05 PDF pt geometric tolerance before/after commit and reopen; no-op edits leave original PDF untouched.
3. **IME, Toolbar & Undo Reliability:** Zero lost/duplicated Chinese IME composition (Windows GNU Phase 1; macOS Apple Silicon Phase 2); zero typing-induced toolbar jitter; one committed paragraph edit per document-level Undo.
4. **PDF, Scan & Save Integrity:** Zero drift on untouched glyphs; shared Forms/Images isolated via copy-on-write; zero cumulative scan degradation; serialized save coordinator prevents out-of-order overwrites and data loss.
5. **100% Offline Pure-Rust Delivery:** Default Windows GNU build executes completely offline without developer tools or unapproved native C++ runtimes.

---

## 9. Builder Check Resolutions (Explicit Architect Calls)

1. **Inline Rich-Text Spans Across Both Engines:** `cosmic-text::Buffer::set_rich_text` (`AttrsList`) is used uniformly so electronic paragraphs preserve inline bold/italic/color/font/size spans and support selection-scoped formatting, and scanned replacements likewise support selection-scoped font/bold/color spans.
2. **Blank-Space Text Insertion, Block Deletion & `框选修复` Scope:**
   - Clearing all text in a block (or choosing `删除段落`) suppresses/erases the block cleanly.
   - Double-clicking blank page space under `编辑` inserts a new vector text block (`InsertParagraph`, defaulting to the page's dominant body font/size or `11pt` system CJK/Latin font).
   - `框选修复` supports **both** pure background repair (`智能擦除`) and typing replacement text (`替换文字`), and serves as the fallback repair mechanism for `ManualRegionOnly` vector/outlined/curved regions by compositing from the rendered page surface into a `/FlateDecode` image XObject patch.
3. **Encrypted PDFs (`/Encrypt`):** Owner-locked PDFs with an empty user password unlock automatically on open (saving decrypted output after notifying the user); user-password PDFs prompt for the password via native modal and open if standard RC4/AES-128/AES-256 decryption succeeds (otherwise surfacing an actionable `无法解锁此加密规范` diagnostic).
4. **Portable Packaging & Assets Layout:** Ships on Windows as a clean portable folder (`pdf-editor.exe` + `assets/models/` pre-bundled offline `PP-OCRv4` weights + `assets/fonts/` optional drop-in redistributable CJK fonts, storing recent-file config in `%APPDATA%\pdf-editor`), mapping cleanly on macOS to `PDFEditor.app/Contents/Resources/{models,fonts}` inside a `.dmg`.
5. **v1 `导出 ▾` Menu Scope:** Exposes `另存为 PDF… (Ctrl/Cmd+Shift+S)` and `导出页面为 PNG 图片…` in v1 (reusing the `hayro` rasterizer); `.docx` reflow export remains hidden until Milestone 2 rather than exposing a placeholder button.

