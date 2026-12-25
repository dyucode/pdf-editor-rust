use std::collections::{HashMap, HashSet};
use lopdf::{Dictionary, Document, Object, ObjectId};

use crate::Result;

pub const MAX_FORM_RECURSION_DEPTH: usize = 12;

pub fn resolve_page_object_id(doc: &Document, page_index: u32) -> Result<ObjectId> {
    let pages = doc.get_pages();
    pages
        .get(&(page_index + 1))
        .copied()
        .ok_or_else(|| crate::PdfCoreError::Parse(format!("Page index {page_index} out of bounds")))
}

pub fn obj_as_f64(obj: &Object) -> Option<f64> {
    match obj {
        Object::Integer(i) => Some(*i as f64),
        Object::Real(f) => Some(*f as f64),
        _ => None,
    }
}

pub fn resolve_dict<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Dictionary> {
    match obj {
        Object::Dictionary(d) => Some(d),
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        Object::Stream(s) => Some(&s.dict),
        _ => None,
    }
}

pub fn resolve_obj<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    match obj {
        Object::Reference(id) => doc.get_object(*id).unwrap_or(obj),
        _ => obj,
    }
}

pub fn get_inherited_page_attr<'a>(
    doc: &'a Document,
    page_id: ObjectId,
    key: &[u8],
) -> Option<&'a Object> {
    let mut current_id = Some(page_id);
    let mut visited = HashSet::new();
    while let Some(oid) = current_id {
        if !visited.insert(oid) {
            break;
        }
        let dict = doc.get_dictionary(oid).ok()?;
        if let Ok(val) = dict.get(key) {
            return Some(resolve_obj(doc, val));
        }
        current_id = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }
    None
}

pub fn get_inherited_resources(doc: &Document, page_id: ObjectId) -> Dictionary {
    if let Some(obj) = get_inherited_page_attr(doc, page_id, b"Resources") {
        if let Some(d) = resolve_dict(doc, obj) {
            return d.clone();
        }
    }
    Dictionary::new()
}

pub const MAX_CONTENTS_ARRAY_DEPTH: usize = 16;

pub fn get_page_content_stream_ids(doc: &Document, page_id: ObjectId) -> Vec<ObjectId> {
    let Ok(page_dict) = doc.get_dictionary(page_id) else {
        return Vec::new();
    };
    let Ok(contents) = page_dict.get(b"Contents") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut active_ancestors = Vec::new();
    collect_content_stream_ids_rec(doc, contents, &mut out, &mut active_ancestors, 0);
    out
}

fn collect_content_stream_ids_rec(
    doc: &Document,
    obj: &Object,
    out: &mut Vec<ObjectId>,
    active_ancestors: &mut Vec<ObjectId>,
    depth: usize,
) {
    if depth > MAX_CONTENTS_ARRAY_DEPTH {
        return;
    }
    match obj {
        Object::Reference(id) => {
            // R2-B3: Detect cycles along active recursion ancestry ONLY — preserve repeated sibling stream references!
            if active_ancestors.contains(id) {
                return;
            }
            active_ancestors.push(*id);
            match doc.get_object(*id) {
                Ok(Object::Stream(_)) => out.push(*id),
                Ok(Object::Array(arr)) => {
                    for item in arr {
                        collect_content_stream_ids_rec(
                            doc,
                            item,
                            out,
                            active_ancestors,
                            depth + 1,
                        );
                    }
                }
                Ok(nested @ Object::Reference(_)) => {
                    collect_content_stream_ids_rec(
                        doc,
                        nested,
                        out,
                        active_ancestors,
                        depth + 1,
                    );
                }
                _ => {}
            }
            active_ancestors.pop();
        }
        Object::Array(arr) => {
            for item in arr {
                collect_content_stream_ids_rec(doc, item, out, active_ancestors, depth + 1);
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimpleFontEncoding {
    Standard,
    WinAnsi,
    MacRoman,
    Custom,
}

#[derive(Debug, Clone)]
pub struct PdfFontInfo {
    pub postscript_name: String,
    pub is_type0: bool,
    pub is_two_byte_cid: bool,
    pub encoding_verified: bool,
    pub simple_encoding: SimpleFontEncoding,
    pub has_explicit_dw_or_w: bool,
    pub has_custom_differences: bool,
    pub to_unicode: HashMap<u32, String>,
    pub widths: HashMap<u32, f64>,
    pub default_width: f64,
    pub bold: bool,
    pub italic: bool,
}

impl Default for PdfFontInfo {
    fn default() -> Self {
        Self {
            postscript_name: "Helvetica".to_string(),
            is_type0: false,
            is_two_byte_cid: false,
            encoding_verified: true,
            simple_encoding: SimpleFontEncoding::WinAnsi,
            has_explicit_dw_or_w: false,
            has_custom_differences: false,
            to_unicode: HashMap::new(),
            widths: HashMap::new(),
            default_width: 556.0,
            bold: false,
            italic: false,
        }
    }
}

impl PdfFontInfo {
    pub fn decode_bytes(&self, bytes: &[u8]) -> Vec<(Vec<u8>, u32, String)> {
        let mut out = Vec::new();
        if self.is_two_byte_cid {
            let mut i = 0;
            while i < bytes.len() {
                if i + 1 < bytes.len() {
                    let code = ((bytes[i] as u32) << 8) | (bytes[i + 1] as u32);
                    let raw = vec![bytes[i], bytes[i + 1]];
                    let uni = self
                        .to_unicode
                        .get(&code)
                        .cloned()
                        .or_else(|| char::from_u32(code).map(|c| c.to_string()))
                        .unwrap_or_else(|| "\u{FFFD}".to_string());
                    out.push((raw, code, uni));
                    i += 2;
                } else {
                    let code = bytes[i] as u32;
                    let uni = self
                        .to_unicode
                        .get(&code)
                        .cloned()
                        .unwrap_or_else(|| (bytes[i] as char).to_string());
                    out.push((vec![bytes[i]], code, uni));
                    i += 1;
                }
            }
        } else {
            for &b in bytes {
                let code = b as u32;
                let uni = self
                    .to_unicode
                    .get(&code)
                    .cloned()
                    .unwrap_or_else(|| decode_win_ansi_byte(b).to_string());
                out.push((vec![b], code, uni));
            }
        }
        out
    }

    /// Returns `(width_thousandths, is_exact_for_this_glyph)` resolved strictly from the font's
    /// character encoding and verified metrics — never from `/ToUnicode` guesses (fixes R2-M3).
    pub fn glyph_width_thousandths(&self, code: u32, _unicode: &str) -> (f64, bool) {
        if self.is_type0 {
            if !self.encoding_verified {
                return (self.default_width, false);
            }
            if let Some(&w) = self.widths.get(&code) {
                return (w, true);
            }
            return (self.default_width, self.has_explicit_dw_or_w);
        }
        if let Some(&w) = self.widths.get(&code) {
            return (w, true);
        }
        if !self.has_custom_differences && self.encoding_verified && code <= 0xFF {
            if let Some(enc_ch) = decode_standard14_encoded_byte(code as u8, self.simple_encoding) {
                if let Some(afm_w) =
                    standard14_afm_width(&self.postscript_name, self.bold, self.italic, enc_ch)
                {
                    return (afm_w, true);
                }
            }
        }
        (self.default_width, false)
    }

    /// Independently verifies whether character code `code` decodes to a trustworthy Unicode string
    /// (either via an explicit `/ToUnicode` entry or a verified standard single-byte encoding without
    /// custom `/Differences` — fixes B3).
    pub fn has_verified_unicode_for_code(&self, code: u32) -> bool {
        if self.to_unicode.contains_key(&code) {
            return true;
        }
        if self.is_type0 || self.has_custom_differences || !self.encoding_verified || code > 0xFF {
            return false;
        }
        let b = code as u8;
        match self.simple_encoding {
            SimpleFontEncoding::Custom => false,
            SimpleFontEncoding::WinAnsi => {
                (0x20..=0x7E).contains(&b)
                    || matches!(b, 0x80 | 0x91..=0x97)
                    || b >= 0xA0
            }
            SimpleFontEncoding::MacRoman => (0x20..=0x7E).contains(&b),
            SimpleFontEncoding::Standard => {
                (0x20..=0x7E).contains(&b) && b != 0x27 && b != 0x60
            }
        }
    }
}

fn decode_standard14_encoded_byte(b: u8, enc: SimpleFontEncoding) -> Option<char> {
    match enc {
        SimpleFontEncoding::Custom => None,
        SimpleFontEncoding::WinAnsi => {
            if (0x20..=0x7E).contains(&b) {
                Some(b as char)
            } else {
                None
            }
        }
        SimpleFontEncoding::MacRoman => {
            if (0x20..=0x7E).contains(&b) {
                Some(b as char)
            } else {
                None
            }
        }
        SimpleFontEncoding::Standard => {
            // In Adobe StandardEncoding, 0x20..=0x7E match ASCII except 0x27 (quoteright) & 0x60 (quoteleft)
            if (0x20..=0x7E).contains(&b) && b != 0x27 && b != 0x60 {
                Some(b as char)
            } else {
                None
            }
        }
    }
}

fn is_standard14_font_name(ps_name: &str) -> bool {
    let clean = ps_name
        .to_ascii_lowercase()
        .replace(['-', '_', ' ', ','], "");
    matches!(
        clean.as_str(),
        "helvetica"
            | "helveticabold"
            | "helveticaoblique"
            | "helveticaboldoblique"
            | "arial"
            | "arialmt"
            | "arialbold"
            | "arialboldmt"
            | "arialitalic"
            | "arialitalicmt"
            | "timesroman"
            | "timesbold"
            | "timesitalic"
            | "timesbolditalic"
            | "timesnewroman"
            | "timesnewromanpsmt"
            | "timesnewromanpsboldmt"
            | "courier"
            | "courierbold"
            | "courieroblique"
            | "courierboldoblique"
            | "couriernew"
            | "couriernewpsmt"
    )
}

fn standard14_afm_width(ps_name: &str, is_bold: bool, is_italic: bool, ch: char) -> Option<f64> {
    if !is_standard14_font_name(ps_name) {
        return None;
    }
    let clean = ps_name
        .to_ascii_lowercase()
        .replace(['-', '_', ' ', ','], "");
    if clean.starts_with("courier") {
        return if ch.is_ascii() { Some(600.0) } else { None };
    }
    if clean.starts_with("times") {
        let w = match (is_bold, is_italic) {
            (true, true) => match ch {
                ' ' | ',' | '.' => 250,
                '!' | ':' | ';' | 'I' => 389,
                '"' => 555,
                '#' | '$' | '0'..='9' | '+' | '<' | '=' | '>' | '?' | '_' | 'a' | 'b' | 'd'
                | 'g' | 'h' | 'k' | 'n' | 'o' | 'p' | 'q' | 'u' | 'v' | 'x' | 'y' => 500,
                '%' => 833,
                '&' | 'G' | 'M' | 'O' | 'Q' => 778,
                '\'' | 'i' | 'j' | 'l' | 't' => 278,
                '(' | ')' | '-' | '[' | ']' | 'f' => 333,
                '*' => 500,
                '/' | '\\' => 278,
                '@' => 832,
                'A' | 'B' | 'C' | 'E' | 'K' | 'R' | 'V' | 'X' | 'w' => 667,
                'D' | 'H' | 'N' | 'U' => 722,
                'F' | 'L' | 'P' | 'T' | 'Y' | 'Z' => 611,
                'J' => 444,
                'S' => 556,
                'W' => 889,
                '^' => 570,
                '`' => 333,
                'c' | 'e' | 'z' => 444,
                'm' => 778,
                'r' | 's' => 389,
                '{' | '}' => 348,
                '|' => 220,
                '~' => 570,
                _ => return None,
            },
            (false, true) => match ch {
                ' ' | ',' | '.' => 250,
                '!' | '(' | ')' | '-' | ':' | ';' | 'I' | '[' | ']' => 333,
                '"' => 420,
                '#' | '$' | '0'..='9' | '?' | '_' | 'a' | 'b' | 'd' | 'g' | 'h' | 'n' | 'o'
                | 'p' | 'q' | 'u' => 500,
                '%' => 833,
                '&' | 'G' | 'O' | 'Q' | 'm' => 778,
                '\'' => 214,
                '*' => 500,
                '+' | '<' | '=' | '>' | '^' | '~' => 675,
                '/' | '\\' | 'f' | 'i' | 'j' | 'l' | 't' => 278,
                '@' => 920,
                'A' | 'B' | 'E' | 'F' | 'P' | 'R' | 'T' | 'V' | 'X' | 'Y' => 611,
                'C' | 'K' | 'w' => 667,
                'D' | 'H' | 'N' | 'U' => 722,
                'J' | 'c' | 'e' | 'k' | 'v' | 'x' | 'y' => 444,
                'L' | 'Z' => 556,
                'M' => 833,
                'S' => 500,
                'W' => 889,
                '`' => 333,
                'r' | 's' | 'z' => 389,
                '{' | '}' => 400,
                '|' => 275,
                _ => return None,
            },
            (true, false) => match ch {
                ' ' | ',' | '.' | ':' | ';' => 250,
                '!' | '\'' | '|' | 'I' => 333,
                '"' => 555,
                '#' | '0'..='9' | '+' | '<' | '=' | '>' | '~' => 500,
                '$' => 500,
                '%' => 1000,
                '&' => 833,
                '(' | ')' | '-' | '[' | ']' | 'f' | 'r' | 't' => 333,
                '*' => 500,
                '/' | '\\' => 278,
                '?' => 500,
                '@' => 930,
                'A' | 'C' | 'D' | 'H' | 'N' | 'R' | 'U' | 'V' | 'X' | 'Y' => 722,
                'B' | 'E' | 'K' | 'S' | 'T' | 'Z' => 667,
                'F' => 611,
                'G' | 'O' | 'Q' => 778,
                'J' => 500,
                'L' => 667,
                'M' => 944,
                'P' => 611,
                'W' => 1000,
                '^' => 581,
                '_' => 500,
                '`' => 333,
                'a' | 'g' | 'o' | 's' => 500,
                'b' | 'd' | 'h' | 'k' | 'n' | 'p' | 'q' | 'u' | 'v' | 'x' | 'y' => 556,
                'c' | 'e' | 'z' => 444,
                'i' | 'l' => 278,
                'j' => 333,
                'm' => 833,
                'w' => 722,
                '{' | '}' => 394,
                _ => return None,
            },
            (false, false) => match ch {
                ' ' | ',' | '.' => 250,
                '!' | '(' | ')' | '-' | 'I' | '[' | ']' | 'f' | 'r' => 333,
                '"' => 408,
                '#' | '$' | '0'..='9' | '_' | 'a' | 'b' | 'd' | 'g' | 'h' | 'k' | 'n' | 'o'
                | 'p' | 'q' | 'u' | 'v' | 'x' | 'y' => 500,
                '%' => 833,
                '&' => 778,
                '\'' => 180,
                '*' => 500,
                '+' | '<' | '=' | '>' => 564,
                '/' | ':' | ';' | '\\' | 'i' | 'j' | 'l' | 't' => 278,
                '?' | 'c' | 'e' | 'z' => 444,
                '@' => 921,
                'A' | 'D' | 'G' | 'H' | 'N' | 'O' | 'Q' | 'U' | 'V' | 'X' | 'Y' => 722,
                'B' | 'C' | 'R' => 667,
                'E' | 'L' | 'T' | 'Z' => 611,
                'F' | 'P' | 'S' => 556,
                'J' | 's' => 389,
                'K' => 722,
                'M' => 889,
                'W' => 944,
                '^' => 469,
                '`' => 333,
                'm' => 778,
                'w' => 722,
                '{' | '}' => 480,
                '|' => 200,
                '~' => 541,
                _ => return None,
            },
        };
        return Some(w as f64);
    }
    if clean.starts_with("helvetica") || clean.starts_with("arial") {
        let w = if is_bold {
            match ch {
                ' ' | ',' | '.' | '/' | '\\' | 'I' | 'i' | 'j' | 'l' => 278,
                '!' | '(' | ')' | '-' | ':' | ';' | '[' | ']' | 'f' | 't' => 333,
                '"' => 474,
                '#' | '$' | '0'..='9' | '_' | 'a' | 'c' | 'e' | 's' | 'v' | 'x' | 'y' => 556,
                '%' => 889,
                '&' | 'A' | 'B' | 'C' | 'D' | 'H' | 'K' | 'N' | 'R' | 'U' | 'V' | 'X' | 'Y' => 722,
                '\'' => 238,
                '*' | 'r' => 389,
                '+' | '<' | '=' | '>' | '^' | '~' => 584,
                '?' | 'E' | 'L' | 'P' | 'S' | 'T' | 'Z' | 'b' | 'd' | 'g' | 'h' | 'k' | 'n'
                | 'o' | 'p' | 'q' | 'u' => 611,
                '@' => 975,
                'F' => 611,
                'G' | 'O' | 'Q' => 778,
                'J' => 556,
                'M' => 833,
                'W' => 944,
                '`' => 333,
                'm' => 889,
                'w' => 778,
                'z' => 500,
                '{' | '}' => 389,
                '|' => 280,
                _ => return None,
            }
        } else {
            match ch {
                ' ' | '!' | ',' | '.' | '/' | ':' | ';' | 'I' | '[' | '\\' | ']' | 'f' | 't' => 278,
                '"' => 355,
                '#' | '$' | '0'..='9' | '?' | 'L' | '_' | 'a' | 'b' | 'd' | 'e' | 'g' | 'h'
                | 'n' | 'o' | 'p' | 'q' | 'u' => 556,
                '%' => 889,
                '&' | 'A' | 'B' | 'E' | 'K' | 'P' | 'S' | 'V' | 'X' | 'Y' => 667,
                '\'' => 191,
                '(' | ')' | '-' | '`' | 'r' => 333,
                '*' => 389,
                '+' | '<' | '=' | '>' | '~' => 584,
                '@' => 1015,
                'C' | 'D' | 'H' | 'N' | 'R' | 'U' | 'w' => 722,
                'F' | 'T' | 'Z' => 611,
                'G' | 'O' | 'Q' => 778,
                'J' | 'c' | 'k' | 's' | 'v' | 'x' | 'y' | 'z' => 500,
                'M' | 'm' => 833,
                'W' => 944,
                '^' => 469,
                'i' | 'j' | 'l' => 222,
                '{' | '}' => 334,
                '|' => 260,
                _ => return None,
            }
        };
        return Some(w as f64);
    }
    None
}

fn decode_win_ansi_byte(b: u8) -> char {
    match b {
        0x80 => '€',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        _ => b as char,
    }
}

pub fn parse_fonts_from_resources(
    doc: &Document,
    resources: &Dictionary,
) -> HashMap<Vec<u8>, PdfFontInfo> {
    let mut map = HashMap::new();
    let Ok(font_entry) = resources.get(b"Font") else {
        return map;
    };
    let Some(font_dict) = resolve_dict(doc, font_entry) else {
        return map;
    };
    for (name, f_obj) in font_dict.iter() {
        if let Some(f_dict) = resolve_dict(doc, f_obj) {
            map.insert(name.clone(), parse_single_font(doc, f_dict));
        }
    }
    map
}

fn parse_single_font(doc: &Document, f_dict: &Dictionary) -> PdfFontInfo {
    let subtype = f_dict
        .get(b"Subtype")
        .ok()
        .and_then(|o| o.as_name().ok())
        .unwrap_or(b"Type1");
    let base_font = f_dict
        .get(b"BaseFont")
        .ok()
        .and_then(|o| o.as_name().ok())
        .map(|n| String::from_utf8_lossy(n).to_string())
        .unwrap_or_else(|| "Unknown".to_string());

    let lower = base_font.to_ascii_lowercase();
    let mut bold = lower.contains("bold") || lower.contains("heavy") || lower.contains("black");
    let mut italic = lower.contains("italic") || lower.contains("oblique");

    let is_type0 = subtype == b"Type0";
    let (is_two_byte_cid, mut encoding_verified) = if is_type0 {
        match f_dict.get(b"Encoding").ok().map(|o| resolve_obj(doc, o)) {
            Some(Object::Name(enc)) => {
                let two_byte = enc == b"Identity-H"
                    || enc == b"Identity-V"
                    || enc.ends_with(b"-UCS2-H")
                    || enc.ends_with(b"-UCS2-V")
                    || enc.ends_with(b"-UTF16-H")
                    || enc.ends_with(b"-UTF16-V");
                // R3-M1: Only horizontal `Identity-H` guarantees character code == CID in `/W`!
                let verified_horizontal_identity = enc == b"Identity-H";
                (two_byte, verified_horizontal_identity)
            }
            _ => (true, false),
        }
    } else {
        (false, true)
    };
    let mut simple_encoding = SimpleFontEncoding::Standard;
    let mut default_width = if is_type0 { 1000.0 } else { 556.0 };
    let mut widths = HashMap::new();
    let mut has_explicit_dw_or_w = false;
    let mut has_custom_differences = false;

    if !is_type0 {
        if let Ok(enc_obj) = f_dict.get(b"Encoding") {
            match resolve_obj(doc, enc_obj) {
                Object::Name(enc_name) => {
                    simple_encoding = match enc_name.as_slice() {
                        b"WinAnsiEncoding" => SimpleFontEncoding::WinAnsi,
                        b"MacRomanEncoding" => SimpleFontEncoding::MacRoman,
                        b"StandardEncoding" => SimpleFontEncoding::Standard,
                        _ => {
                            encoding_verified = false;
                            SimpleFontEncoding::Custom
                        }
                    };
                }
                Object::Dictionary(enc_dict) => {
                    if let Ok(base_name) = enc_dict.get(b"BaseEncoding").and_then(|o| o.as_name()) {
                        simple_encoding = match base_name {
                            b"WinAnsiEncoding" => SimpleFontEncoding::WinAnsi,
                            b"MacRomanEncoding" => SimpleFontEncoding::MacRoman,
                            b"StandardEncoding" => SimpleFontEncoding::Standard,
                            _ => SimpleFontEncoding::Custom,
                        };
                    }
                    if enc_dict.get(b"Differences").is_ok() {
                        has_custom_differences = true;
                        simple_encoding = SimpleFontEncoding::Custom;
                    }
                }
                _ => {
                    encoding_verified = false;
                    simple_encoding = SimpleFontEncoding::Custom;
                }
            }
        }
    }

    if is_type0 {
        if let Ok(desc_obj) = f_dict.get(b"DescendantFonts") {
            if let Object::Array(arr) = resolve_obj(doc, desc_obj) {
                if let Some(first) = arr.first() {
                    if let Some(cid_dict) = resolve_dict(doc, first) {
                        if let Some(dw) = cid_dict
                            .get(b"DW")
                            .ok()
                            .and_then(|o| obj_as_f64(resolve_obj(doc, o)))
                        {
                            default_width = dw;
                            has_explicit_dw_or_w = true;
                        }
                        if let Ok(w_obj) = cid_dict.get(b"W") {
                            if let Object::Array(w_arr) = resolve_obj(doc, w_obj) {
                                parse_cid_w_array(doc, w_arr, &mut widths);
                                if !widths.is_empty() {
                                    has_explicit_dw_or_w = true;
                                }
                            }
                        }
                        apply_descriptor_flags(doc, cid_dict, &mut bold, &mut italic);
                    }
                }
            }
        }
    } else {
        apply_descriptor_flags(doc, f_dict, &mut bold, &mut italic);
        let first_char = f_dict
            .get(b"FirstChar")
            .ok()
            .and_then(|o| resolve_obj(doc, o).as_i64().ok())
            .unwrap_or(0) as u32;
        if let Ok(w_obj) = f_dict.get(b"Widths") {
            if let Object::Array(w_arr) = resolve_obj(doc, w_obj) {
                for (idx, item) in w_arr.iter().enumerate() {
                    if let Some(val) = obj_as_f64(resolve_obj(doc, item)) {
                        widths.insert(first_char + idx as u32, val);
                    }
                }
            }
        }
    }

    let mut to_unicode = HashMap::new();
    if let Ok(tu_obj) = f_dict.get(b"ToUnicode") {
        if let Object::Stream(s) = resolve_obj(doc, tu_obj) {
            let bytes = s
                .decompressed_content()
                .unwrap_or_else(|_| s.content.clone());
            parse_tounicode_cmap(&bytes, &mut to_unicode);
        }
    }

    PdfFontInfo {
        postscript_name: base_font,
        is_type0,
        is_two_byte_cid,
        encoding_verified,
        simple_encoding,
        has_explicit_dw_or_w,
        has_custom_differences,
        to_unicode,
        widths,
        default_width,
        bold,
        italic,
    }
}

fn apply_descriptor_flags(
    doc: &Document,
    font_dict: &Dictionary,
    bold: &mut bool,
    italic: &mut bool,
) {
    if let Ok(fd_obj) = font_dict.get(b"FontDescriptor") {
        if let Some(fd) = resolve_dict(doc, fd_obj) {
            if let Some(flags) = fd.get(b"Flags").ok().and_then(|o| o.as_i64().ok()) {
                if (flags & (1 << 6)) != 0 {
                    *italic = true;
                }
                if (flags & (1 << 18)) != 0 {
                    *bold = true;
                }
            }
        }
    }
}

fn parse_cid_w_array(doc: &Document, w_arr: &[Object], out: &mut HashMap<u32, f64>) {
    let mut i = 0;
    while i + 1 < w_arr.len() {
        let Some(c_first) = resolve_obj(doc, &w_arr[i]).as_i64().ok().map(|v| v as u32) else {
            i += 1;
            continue;
        };
        let next = resolve_obj(doc, &w_arr[i + 1]);
        match next {
            Object::Array(sub) => {
                for (offset, w_item) in sub.iter().enumerate() {
                    if let Some(w) = obj_as_f64(resolve_obj(doc, w_item)) {
                        out.insert(c_first + offset as u32, w);
                    }
                }
                i += 2;
            }
            _ => {
                if i + 2 < w_arr.len() {
                    if let (Some(c_last), Some(w)) = (
                        resolve_obj(doc, next).as_i64().ok().map(|v| v as u32),
                        obj_as_f64(resolve_obj(doc, &w_arr[i + 2])),
                    ) {
                        for cid in c_first..=c_last.min(c_first + 65535) {
                            out.insert(cid, w);
                        }
                    }
                    i += 3;
                } else {
                    break;
                }
            }
        }
    }
}

fn parse_tounicode_cmap(data: &[u8], map: &mut HashMap<u32, String>) {
    let text = String::from_utf8_lossy(data);
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] == "beginbfchar" {
            i += 1;
            while i < tokens.len() && tokens[i] != "endbfchar" {
                if i + 1 < tokens.len() {
                    if let (Some(src), Some(dst_str)) =
                        (parse_hex_u32(tokens[i]), parse_hex_utf16(tokens[i + 1]))
                    {
                        map.insert(src, dst_str);
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            }
        } else if tokens[i] == "beginbfrange" {
            i += 1;
            while i < tokens.len() && tokens[i] != "endbfrange" {
                if i + 2 < tokens.len() {
                    if let (Some(start), Some(end)) =
                        (parse_hex_u32(tokens[i]), parse_hex_u32(tokens[i + 1]))
                    {
                        let target = tokens[i + 2];
                        if target.starts_with('[') {
                            // Collect bracketed destinations
                            let mut j = i + 2;
                            let mut joined = String::new();
                            while j < tokens.len() {
                                joined.push_str(tokens[j]);
                                joined.push(' ');
                                if tokens[j].ends_with(']') {
                                    break;
                                }
                                j += 1;
                            }
                            let inner = joined.trim().trim_start_matches('[').trim_end_matches(']');
                            for (offset, hex_tok) in inner.split_whitespace().enumerate() {
                                let code = start + offset as u32;
                                if code <= end {
                                    if let Some(s) = parse_hex_utf16(hex_tok) {
                                        map.insert(code, s);
                                    }
                                }
                            }
                            i = (j + 1).min(tokens.len());
                            continue;
                        } else if let Some(base_str) = parse_hex_utf16(target) {
                            let mut chars: Vec<u32> = base_str.chars().map(|c| c as u32).collect();
                            for offset in 0..=(end.saturating_sub(start)).min(4096) {
                                let s: String = chars
                                    .iter()
                                    .filter_map(|&cp| char::from_u32(cp))
                                    .collect();
                                if !s.is_empty() {
                                    map.insert(start + offset, s);
                                }
                                if let Some(last) = chars.last_mut() {
                                    *last += 1;
                                }
                            }
                            i += 3;
                            continue;
                        }
                    }
                }
                i += 1;
            }
        }
        i += 1;
    }
}

fn parse_hex_u32(tok: &str) -> Option<u32> {
    let clean = tok.trim().trim_start_matches('<').trim_end_matches('>');
    if clean.is_empty() || clean.len() > 8 || !clean.is_ascii() {
        return None;
    }
    u32::from_str_radix(clean, 16).ok()
}

fn parse_hex_utf16(tok: &str) -> Option<String> {
    let clean = tok.trim().trim_start_matches('<').trim_end_matches('>');
    if clean.is_empty() || !clean.is_ascii() {
        return None;
    }
    if clean.len() <= 2 {
        let b = u8::from_str_radix(clean, 16).ok()?;
        return Some((b as char).to_string());
    }
    let bytes = clean.as_bytes();
    let mut u16s = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        let s = std::str::from_utf8(chunk).ok()?;
        let unit = u16::from_str_radix(s, 16).ok()?;
        u16s.push(unit);
    }
    if u16s.is_empty() {
        return None;
    }
    String::from_utf16(&u16s).ok()
}
