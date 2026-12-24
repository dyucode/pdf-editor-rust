use hayro::hayro_syntax::Pdf;
use lopdf::Document;

use crate::{PdfCoreError, Result};

pub fn validate_pdf_bytes(bytes: &[u8]) -> Result<u32> {
    if !bytes.starts_with(b"%PDF-") {
        return Err(PdfCoreError::Parse("Missing %PDF- header".to_string()));
    }
    let doc = Document::load_mem(bytes)
        .map_err(|e| PdfCoreError::Parse(format!("Validation lopdf load failed: {e}")))?;
    let page_count = doc.get_pages().len() as u32;
    if page_count == 0 {
        return Err(PdfCoreError::Parse("Validated PDF has 0 pages".to_string()));
    }
    let hayro_pdf = Pdf::new(bytes.to_vec())
        .map_err(|e| PdfCoreError::Parse(format!("Validation hayro load failed: {e}")))?;
    if hayro_pdf.pages().len() != page_count as usize {
        return Err(PdfCoreError::Parse("Page count mismatch between parsers".to_string()));
    }
    Ok(page_count)
}

pub fn pdf_has_digital_signature(doc: &Document) -> bool {
    for (_, obj) in &doc.objects {
        if let Ok(dict) = obj.as_dict() {
            if dict.get(b"Type").ok().and_then(|o| o.as_name().ok()) == Some(b"Sig")
                || dict.get(b"FT").ok().and_then(|o| o.as_name().ok()) == Some(b"Sig")
            {
                return true;
            }
        }
    }
    false
}
