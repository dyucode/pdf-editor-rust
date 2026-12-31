# PDF Editor Rust

[中文说明](README_CN.md)

A desktop PDF editor written in Rust.

Edit native PDF text with automatic font matching and reflow, recognize text in scanned pages with offline OCR, and repair selected regions using local background reconstruction and authentic glyphs sampled from the same page.

Editing and OCR work completely offline by default. AI font synthesis is optional and disabled unless explicitly configured.

## Features

- **Native PDF text editing** — Edit existing text blocks in place with paragraph reflow, kinsoku punctuation rules, subset font embedding, and copy-on-write isolation for shared Form XObjects and content streams.
- **Insert & rearrange text** — Add new native text blocks, resize frames, adjust font family, size, bold/italic, color, and alignment.
- **Offline scanned-PDF OCR** — Bundled pure-Rust ONNX inference (`tract-onnx` + PP-OCRv4 models) runs locally with zero Python or cloud dependency.
- **Region erase & background repair** — Select any region on a scanned page to recognize text or erase ink using local Telea inpainting with ruled-line protection.
- **Visual font fitting & same-page glyph reuse** — Reverse-matches scanned crops against local system fonts (fitting stroke weight, horizontal scale, and scan blur) and optionally stamps authentic scanned character pixels from the same page when editing dates, numbers, or serial codes.
- **Compare original, undo/redo & safe saves** — Non-destructive revision history, instant original-page comparison, atomic sibling-file saving with external modification checks, auto-unlock/password prompts, and PNG export.

## Platform support

| Platform | Status |
|---|---|
| Windows (x64) | Built, packaged (Inno Setup), and tested |
| macOS | Cross-platform architecture implemented; release verification pending |

## Build & test

```bash
# Run full release test suite
cargo test --release --workspace

# Build desktop binary
cargo build --release -p pdf-desktop --bin pdf-editor
```

> On Windows with the `windows-gnu` toolchain, ensure Cargo and MinGW-w64 `bin` directories are on `PATH`.

## Optional AI font synthesis

For rare stamps, legacy typefaces, or handwritten scans where local fonts and same-page glyph reuse are not enough, you can optionally configure a provider under **`⋯` → AI Font Synthesis Settings**:

- **Disabled (default)** — Zero network requests, no API key required.
- **Local HTTP** — Local inference service (`127.0.0.1` by default; optional opt-in restricted to private RFC 1918 / `.local` / `.lan` LAN hosts).
- **OpenAI-compatible** — Custom base URL and API key targeting `/v1/images/edits` (default model: `gpt-image-2.5-sunburst`).
- **Google Gemini** — Gemini Interactions API (`v1beta/interactions`, default model: `gemini-nano-banana-2.1`).

When enabled and explicitly invoked, the app sends the reference text crop, clean repaired background patch, and source/replacement text to the configured provider. Redirects are disabled, external endpoints require HTTPS, and responses are strictly size- and aspect-ratio-bounded.

> **Credential storage note:** When "Remember API key" is enabled, API keys are currently stored in plaintext in the local per-user `preferences.json` file (restricted to `0600` on Unix/macOS). Uncheck the option to keep keys in memory for the current session only.

## Limitations

Scan repair and AI font synthesis write **visual overlay image objects** onto the page; original PDF streams or image content underneath may remain recoverable. **Do not use this feature for permanent redaction or secure removal of sensitive information.**

## Architecture

- [`crates/pdf-core`](crates/pdf-core) — PDF parsing (`lopdf` + `hayro-syntax`), copy-on-write stream rewriting, revision history, `cosmic-text` shaping & `subsetter` font embedding, Telea scan repair, visual font fitting, canonical same-page glyph atlas, rendering, validation, and atomic saving.
- [`crates/pdf-desktop`](crates/pdf-desktop) — `eframe` / `egui` desktop UI, priority background scheduler, pure-Rust PP-OCRv4 integration, floating toolbar, Chinese IME composition handling, and pluggable AI font synthesis providers.
- [`assets/models`](assets/models) — Bundled PP-OCRv4 detection, recognition, and dictionary files.
- [`installer`](installer) — Windows Inno Setup packaging script.

## License

Licensed under the [MIT License](LICENSE).
