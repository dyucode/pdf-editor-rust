pub mod content;
pub mod document;
pub mod export;
pub mod geometry;
pub mod rendering;
pub mod scan;
pub mod typography;

#[derive(Debug, thiserror::Error)]
pub enum PdfCoreError {
    #[error("PDF parse error: {0}")]
    Parse(String),
    #[error("Typography error: {0}")]
    Typography(String),
    #[error("Font coverage unavailable: {0}")]
    FontUnavailable(String),
    #[error("OCR / Scan error: {0}")]
    Scan(String),
    #[error("Render error: {0}")]
    Render(String),
    #[error("Save / IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("External file modified on disk before save")]
    ExternalModification,
    #[error("Save request superseded by a newer save to the same destination")]
    SupersededSave,
    #[error("Encrypted PDF requires password or unsupported cipher: {0}")]
    Encrypted(String),
}

pub type Result<T> = std::result::Result<T, PdfCoreError>;
