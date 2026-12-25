use std::collections::{BTreeMap, HashMap};
use std::io::Write;

use flate2::write::ZlibEncoder;
use flate2::Compression;
use lopdf::content::Operation;
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream, StringFormat};
use subsetter::GlyphRemapper;

use crate::content::xobjects::get_inherited_resources;
use crate::geometry::{PagePoint, PageViewportTransform, ParagraphGeometry};
use crate::{PdfCoreError, Result};

use super::font_match::{FontCatalog, FontFaceEntry, FontFaceKey};
use super::paragraph::ParagraphLayout;

#[derive(Debug, Clone)]
pub struct EmbeddedParagraphOps {
    pub operations_user_space: Vec<Operation>,
    pub font_resources: Vec<(Vec<u8>, ObjectId)>,
}

fn make_six_letter_subset_prefix(seed_a: u32, seed_b: usize) -> String {
    let mut n = (seed_a as u64).wrapping_mul(1_103_515_245).wrapping_add(seed_b as u64 * 7919 + 12345);
    let mut s = String::with_capacity(6);
    for _ in 0..6 {
        let ch = (b'A' + (n % 26) as u8) as char;
        s.push(ch);
        n /= 26;
    }
    s
}

fn zlib_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data)
        .map_err(|e| PdfCoreError::Typography(format!("zlib compress failed: {e}")))?;
    enc.finish()
        .map_err(|e| PdfCoreError::Typography(format!("zlib finish failed: {e}")))
}

fn build_tounicode_cmap_bytes(cid_to_unicode: &BTreeMap<u16, String>) -> Vec<u8> {
    let mut lines = Vec::new();
    lines.push("/CIDInit /ProcSet findresource begin".to_string());
    lines.push("12 dict begin".to_string());
    lines.push("begincmap".to_string());
    lines.push("/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def".to_string());
    lines.push("/CMapName /Adobe-Identity-UCS def".to_string());
    lines.push("/CMapType 2 def".to_string());
    lines.push("1 begincodespacerange".to_string());
    lines.push("<0000> <FFFF>".to_string());
    lines.push("endcodespacerange".to_string());

    let entries: Vec<(&u16, &String)> = cid_to_unicode
        .iter()
        .filter(|(_, s)| !s.is_empty())
        .collect();
    for chunk in entries.chunks(100) {
        lines.push(format!("{} beginbfchar", chunk.len()));
        for (cid, uni) in chunk {
            let mut hex_utf16 = String::new();
            for u in uni.encode_utf16() {
                hex_utf16.push_str(&format!("{u:04X}"));
            }
            if !hex_utf16.is_empty() {
                lines.push(format!("<{:04X}> <{}>", **cid, hex_utf16));
            }
        }
        lines.push("endbfchar".to_string());
    }

    lines.push("endcmap".to_string());
    lines.push("CMapName currentdict /CMap defineresource pop".to_string());
    lines.push("end".to_string());
    lines.push("end".to_string());
    lines.join("\n").into_bytes()
}

struct PreparedSubsetFont {
    resource_name: Vec<u8>,
    font_obj_id: ObjectId,
    orig_to_subset_gid: HashMap<u16, u16>,
    primary_unicode_for_sub_gid: BTreeMap<u16, String>,
}

fn build_and_embed_subset_face(
    doc: &mut Document,
    entry: &FontFaceEntry,
    used_glyphs: &[(u16, Option<String>)],
    unique_tag: usize,
) -> Result<PreparedSubsetFont> {
    let mut remapper = GlyphRemapper::new();
    remapper.remap(0);

    let mut orig_to_subset_gid = HashMap::new();
    let mut primary_unicode_for_sub_gid: BTreeMap<u16, String> = BTreeMap::new();

    for (orig_gid, single_glyph_uni) in used_glyphs {
        let sub_gid = remapper.remap(*orig_gid);
        orig_to_subset_gid.insert(*orig_gid, sub_gid);
        if let Some(uni) = single_glyph_uni {
            if !uni.is_empty() {
                primary_unicode_for_sub_gid
                    .entry(sub_gid)
                    .or_insert_with(|| uni.clone());
            }
        }
    }

    let subset_bytes = subsetter::subset(&entry.raw_bytes, entry.face_index, &remapper)
        .map_err(|e| PdfCoreError::Typography(format!("Font subsetting failed for {}: {e:?}", entry.family_name)))?;

    let parsed_orig = ttf_parser::Face::parse(&entry.raw_bytes, entry.face_index)
        .map_err(|e| PdfCoreError::Typography(format!("ttf-parser failed: {e:?}")))?;

    let upm = entry.units_per_em.max(1) as f64;
    let scale_1000 = |val: i16| -> i64 { ((val as f64) * 1000.0 / upm).round() as i64 };

    // Build /W array `[ sub_gid [ width ] ... ]`
    let mut w_array: Vec<Object> = Vec::new();
    for (&orig_gid, &sub_gid) in &orig_to_subset_gid {
        let adv_units = parsed_orig
            .glyph_hor_advance(ttf_parser::GlyphId(orig_gid))
            .unwrap_or(entry.units_per_em);
        let w_1000 = ((adv_units as f64) * 1000.0 / upm).round() as i64;
        w_array.push((sub_gid as i64).into());
        w_array.push(Object::Array(vec![w_1000.into()]));
    }

    let is_cff_otf = subset_bytes.len() >= 4 && &subset_bytes[0..4] == b"OTTO";
    let compressed_font = zlib_compress(&subset_bytes)?;
    let mut font_stream_dict = dictionary! {
        "Filter" => "FlateDecode",
        "Length1" => subset_bytes.len() as i64,
    };
    if is_cff_otf {
        font_stream_dict.set("Subtype", "OpenType");
    }
    let font_file_id = doc.add_object(Stream::new(font_stream_dict, compressed_font));

    let clean_ps: String = entry
        .postscript_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let ps_tag = if clean_ps.is_empty() {
        format!("SubFont{unique_tag}")
    } else {
        clean_ps
    };
    let prefix6 = make_six_letter_subset_prefix(font_file_id.0, unique_tag);
    let subset_base_name = format!("{prefix6}+{ps_tag}");

    let bbox = parsed_orig.global_bounding_box();
    let mut desc_dict = dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => Object::Name(subset_base_name.as_bytes().to_vec()),
        "Flags" => 32,
        "FontBBox" => vec![
            scale_1000(bbox.x_min).into(),
            scale_1000(bbox.y_min).into(),
            scale_1000(bbox.x_max).into(),
            scale_1000(bbox.y_max).into(),
        ],
        "ItalicAngle" => if entry.italic { -12 } else { 0 },
        "Ascent" => scale_1000(entry.ascender),
        "Descent" => scale_1000(entry.descender),
        "CapHeight" => scale_1000(entry.ascender),
        "StemV" => if entry.bold { 120 } else { 80 },
    };
    if is_cff_otf {
        desc_dict.set("FontFile3", font_file_id);
    } else {
        desc_dict.set("FontFile2", font_file_id);
    }
    let descriptor_id = doc.add_object(desc_dict);

    let mut cid_dict = dictionary! {
        "Type" => "Font",
        "Subtype" => if is_cff_otf { "CIDFontType0" } else { "CIDFontType2" },
        "BaseFont" => Object::Name(subset_base_name.as_bytes().to_vec()),
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal("Adobe"),
            "Ordering" => Object::string_literal("Identity"),
            "Supplement" => 0,
        },
        "FontDescriptor" => descriptor_id,
        "DW" => 1000,
        "W" => Object::Array(w_array),
    };
    if !is_cff_otf {
        cid_dict.set("CIDToGIDMap", "Identity");
    }
    let cid_font_id = doc.add_object(cid_dict);

    let cmap_raw = build_tounicode_cmap_bytes(&primary_unicode_for_sub_gid);
    let cmap_z = zlib_compress(&cmap_raw)?;
    let tounicode_id = doc.add_object(Stream::new(
        dictionary! { "Filter" => "FlateDecode" },
        cmap_z,
    ));

    let type0_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => Object::Name(subset_base_name.as_bytes().to_vec()),
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![cid_font_id.into()],
        "ToUnicode" => tounicode_id,
    });

    let res_name = format!("FE{}_{}", type0_id.0, unique_tag).into_bytes();
    Ok(PreparedSubsetFont {
        resource_name: res_name,
        font_obj_id: type0_id,
        orig_to_subset_gid,
        primary_unicode_for_sub_gid,
    })
}

fn attach_fonts_to_page_resources(
    doc: &mut Document,
    page_id: ObjectId,
    fonts: &[&PreparedSubsetFont],
) {
    let mut res = get_inherited_resources(doc, page_id);
    let mut font_dict: Dictionary = res
        .get(b"Font")
        .ok()
        .and_then(|o| match o {
            Object::Dictionary(d) => Some(d.clone()),
            Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
            _ => None,
        })
        .unwrap_or_default();

    for f in fonts {
        font_dict.set(f.resource_name.clone(), Object::Reference(f.font_obj_id));
    }
    res.set("Font", Object::Dictionary(font_dict));
    if let Ok(pdict) = doc.get_dictionary_mut(page_id) {
        pdict.set("Resources", Object::Dictionary(res));
    }
}

fn encode_utf16be_bom_bytes(s: &str) -> Vec<u8> {
    let mut bytes = vec![0xFE, 0xFF];
    for u in s.encode_utf16() {
        bytes.push((u >> 8) as u8);
        bytes.push((u & 0xFF) as u8);
    }
    bytes
}

pub fn embed_shaped_paragraph(
    doc: &mut Document,
    page_id: ObjectId,
    catalog: &FontCatalog,
    layout: &ParagraphLayout,
    geometry: &ParagraphGeometry,
    viewport: &PageViewportTransform,
) -> Result<EmbeddedParagraphOps> {
    // R2-M1 / R3-B2: Refuse to silently export tofu/spaces when any non-control character lacked font coverage!
    if !layout.missing_characters.is_empty() {
        return Err(PdfCoreError::FontUnavailable(format!(
            "当前可用字体缺少以下字符的字形轮廓：{:?}，请安装或切换包含该字符的字体后再保存",
            layout.missing_characters
        )));
    }

    if layout.glyphs.is_empty() {
        return Ok(EmbeddedParagraphOps {
            operations_user_space: Vec::new(),
            font_resources: Vec::new(),
        });
    }

    // Group glyphs by FontFaceKey preserving order
    let mut grouped_by_face: BTreeMap<FontFaceKey, Vec<(u16, Option<String>)>> = BTreeMap::new();
    for g in &layout.glyphs {
        let single_uni = if g.cluster_glyph_count == 1 {
            Some(g.unicode_cluster.clone())
        } else {
            None
        };
        grouped_by_face
            .entry(g.face_key)
            .or_default()
            .push((g.original_gid, single_uni));
    }

    let mut prepared_faces: HashMap<FontFaceKey, PreparedSubsetFont> = HashMap::new();
    for (idx, (fkey, pairs)) in grouped_by_face.into_iter().enumerate() {
        let entry = catalog
            .face(&fkey)
            .ok_or_else(|| PdfCoreError::Typography("Missing font entry in catalog".into()))?;
        let prep = build_and_embed_subset_face(doc, entry, &pairs, idx + 1)?;
        prepared_faces.insert(fkey, prep);
    }

    let font_refs: Vec<&PreparedSubsetFont> = prepared_faces.values().collect();
    attach_fonts_to_page_resources(doc, page_id, &font_refs);
    let font_resources: Vec<(Vec<u8>, ObjectId)> = font_refs
        .iter()
        .map(|f| (f.resource_name.clone(), f.font_obj_id))
        .collect();

    let user_unit = viewport.spec.user_unit.max(1e-6);
    let mut ops: Vec<Operation> = Vec::with_capacity(layout.glyphs.len() * 4 + 12);
    ops.push(Operation::new("BT", vec![]));
    // M11: Explicitly normalize inherited PDF text-state parameters (`Tz`, `Ts`, `Tc`, `Tw`)!
    ops.push(Operation::new("Tz", vec![100.into()]));
    ops.push(Operation::new("Ts", vec![0.into()]));
    ops.push(Operation::new("Tc", vec![0.into()]));
    ops.push(Operation::new("Tw", vec![0.into()]));

    let mut cur_font_key: Option<FontFaceKey> = None;
    let mut cur_size_raw: f64 = -1.0;
    let mut cur_color = None;
    let mut cur_syn_bold: Option<bool> = None;
    let mut open_actual_text_span = false;

    for g in &layout.glyphs {
        let prep = &prepared_faces[&g.face_key];
        let sub_gid = prep.orig_to_subset_gid[&g.original_gid];
        let raw_fs = g.font_size_pt / user_unit;

        if cur_color != Some(g.color) {
            let r = (g.color.r as f64) / 255.0;
            let gr = (g.color.g as f64) / 255.0;
            let b = (g.color.b as f64) / 255.0;
            ops.push(Operation::new("rg", vec![r.into(), gr.into(), b.into()]));
            ops.push(Operation::new("RG", vec![r.into(), gr.into(), b.into()]));
            cur_color = Some(g.color);
        }

        if cur_syn_bold != Some(g.synthetic_bold) {
            if g.synthetic_bold {
                ops.push(Operation::new("w", vec![(raw_fs * 0.032).into()]));
                ops.push(Operation::new("Tr", vec![2.into()]));
            } else {
                ops.push(Operation::new("Tr", vec![0.into()]));
            }
            cur_syn_bold = Some(g.synthetic_bold);
        }

        if cur_font_key != Some(g.face_key) || (cur_size_raw - raw_fs).abs() > 1e-4 {
            ops.push(Operation::new(
                "Tf",
                vec![Object::Name(prep.resource_name.clone()), raw_fs.into()],
            ));
            cur_font_key = Some(g.face_key);
            cur_size_raw = raw_fs;
        }

        if g.is_cluster_start && !g.unicode_cluster.is_empty() {
            let needs_cluster_actual_text = g.cluster_glyph_count > 1
                || prep.primary_unicode_for_sub_gid.get(&sub_gid) != Some(&g.unicode_cluster);
            if needs_cluster_actual_text {
                let mut props = Dictionary::new();
                props.set(
                    "ActualText",
                    Object::String(
                        encode_utf16be_bom_bytes(&g.unicode_cluster),
                        StringFormat::Hexadecimal,
                    ),
                );
                ops.push(Operation::new(
                    "BDC",
                    vec![Object::Name(b"Span".to_vec()), Object::Dictionary(props)],
                ));
                open_actual_text_span = true;
            }
        }

        // Compute baseline origin & unit orientation vectors in raw PDF user space (including shaping offsets!)
        let eff_x = g.x_pt + g.x_offset_pt;
        let eff_y = g.baseline_y_pt - g.y_offset_pt;
        let (px0, py0) = geometry.local_to_page.apply(eff_x, eff_y);
        let (px1, py1) = geometry.local_to_page.apply(eff_x + 1.0, eff_y);
        let p_origin = viewport.page_to_pdf(PagePoint::new(px0, py0));
        let p_step = viewport.page_to_pdf(PagePoint::new(px1, py1));
        let dx = p_step.x - p_origin.x;
        let dy = p_step.y - p_origin.y;
        let len = dx.hypot(dy).max(1e-9);
        let ux = dx / len;
        let uy = dy / len;
        let mut vx = -uy;
        let mut vy = ux;
        if g.synthetic_italic {
            vx += 0.21 * ux;
            vy += 0.21 * uy;
        }

        ops.push(Operation::new(
            "Tm",
            vec![
                ux.into(),
                uy.into(),
                vx.into(),
                vy.into(),
                p_origin.x.into(),
                p_origin.y.into(),
            ],
        ));

        let cid_bytes = vec![(sub_gid >> 8) as u8, (sub_gid & 0xFF) as u8];
        ops.push(Operation::new(
            "Tj",
            vec![Object::String(cid_bytes, StringFormat::Hexadecimal)],
        ));

        if g.is_cluster_end && open_actual_text_span {
            ops.push(Operation::new("EMC", vec![]));
            open_actual_text_span = false;
        }
    }

    if open_actual_text_span {
        ops.push(Operation::new("EMC", vec![]));
    }

    ops.push(Operation::new("ET", vec![]));

    Ok(EmbeddedParagraphOps {
        operations_user_space: ops,
        font_resources,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::{
        interpret_page, reconstruct_paragraphs, rewrite_page_streams, LayoutGranularity,
        StreamReplacement,
    };
    use crate::document::{ColorRgba, RichSpan, SourceAnchor, TextAlignment};
    use crate::geometry::{
        PageBoxSpec, PageRotation, PageViewportTransform, ParagraphGeometry, RectPt, ScreenPoint,
    };
    use crate::typography::{
        fit_paragraph_font_scale, shape_paragraph, CaretNavigator, FontCatalog,
    };
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    #[test]
    fn test_kinsoku_prevents_leading_closing_punctuation() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let text = "项目总服务周期延长为二十四个月，自签署协议之日起正式生效。";
        for width in [138.0, 142.0, 146.0, 150.0, 154.0, 162.0] {
            let spans = vec![RichSpan {
                text: text.to_string(),
                font_family: "SimSun".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }];
            let layout = shape_paragraph(
                &mut catalog,
                &spans,
                RectPt::new(0.0, 0.0, width, 120.0),
                1.35,
                TextAlignment::Left,
            );
            assert!(layout.lines.len() >= 2);
            for line in &layout.lines[1..] {
                let slice = &layout.plain_text[line.byte_range.clone()];
                let first_ch = slice.chars().next().unwrap_or(' ');
                assert!(
                    !"，。！？；：、）》】,.!?;:)]}".contains(first_ch),
                    "Kinsoku violated at width {width}: line started with '{first_ch}' in '{slice}'"
                );
            }
        }
    }

    #[test]
    fn test_grapheme_caret_and_hard_vs_soft_breaks() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let text = "第一行标题\n第二行包含English与汉字A\u{0301}组合符";
        let spans = vec![RichSpan {
            text: text.to_string(),
            font_family: "Microsoft YaHei".to_string(),
            font_size_pt: 11.5,
            color: ColorRgba::BLACK,
            bold: false,
            italic: false,
        }];
        let layout = shape_paragraph(
            &mut catalog,
            &spans,
            RectPt::new(0.0, 0.0, 320.0, 100.0),
            1.35,
            TextAlignment::Left,
        );
        assert!(layout.lines.len() >= 2);
        assert!(layout.lines[0].ended_with_hard_break);

        let mut cur = 0usize;
        let mut steps = 0usize;
        while cur < text.len() {
            let stop = CaretNavigator::caret_for_byte(&layout, cur);
            let hit = CaretNavigator::hit_test_local(
                &layout,
                stop.x_pt + 1.0,
                0.5 * (stop.top_y_pt + stop.bottom_y_pt),
            );
            assert!(text.is_char_boundary(hit));
            let next = CaretNavigator::next_grapheme_offset(text, cur);
            assert!(next > cur && text.is_char_boundary(next));
            cur = next;
            steps += 1;
        }
        assert_eq!(cur, text.len());
        assert!(steps > 10);
    }

    #[test]
    fn test_overflow_detection_without_silent_autoshrink() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let long_text = "本条款用于验证默认不自动缩小字号策略：当输入内容明显超出原始段落框高度时，字号必须严格保持 12pt，同时返回准确的超出告警信息。";
        let spans = vec![RichSpan {
            text: long_text.to_string(),
            font_family: "SimSun".to_string(),
            font_size_pt: 12.0,
            color: ColorRgba::BLACK,
            bold: false,
            italic: false,
        }];
        let tight_box = RectPt::new(0.0, 0.0, 220.0, 19.0);
        let layout = shape_paragraph(&mut catalog, &spans, tight_box, 1.35, TextAlignment::Left);
        assert!(layout.overflow.is_some(), "Expected explicit overflow detection");
        let ov = layout.overflow.unwrap();
        assert!(ov.hidden_line_count >= 2);
        assert!(ov.required_height_pt > 40.0);
        assert!(layout
            .glyphs
            .iter()
            .all(|g| (g.font_size_pt - 12.0).abs() < 1e-6));

        let taller_box = RectPt::new(0.0, 0.0, 220.0, 46.0);
        let (scale, fitted) = fit_paragraph_font_scale(
            &mut catalog,
            &spans,
            taller_box,
            1.35,
            TextAlignment::Left,
            0.55,
        );
        assert!(scale < 1.0 && scale >= 0.55);
        assert!(fitted.overflow.is_none());
    }

    #[test]
    fn test_mixed_cjk_latin_ttc_subset_roundtrip_unicode() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);

        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let f1 = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let res_id = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => f1 } });
        let ops = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![60.into(), 740.into()]),
                Operation::new("Tj", vec![Object::string_literal("Legacy English Clause")]),
                Operation::new("ET", vec![]),
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![60.into(), 660.into()]),
                Operation::new("Tj", vec![Object::string_literal("Second Clause Untouched")]),
                Operation::new("ET", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let cid = doc.add_object(Stream::new(dictionary! {}, ops));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_id, "Contents" => cid,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1 },
            ),
        );
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);

        let interp = interpret_page(&doc, 0).unwrap();
        let blocks = reconstruct_paragraphs(&interp, LayoutGranularity::Paragraph, 1);
        assert_eq!(blocks.len(), 2);
        let target = &blocks[0];
        let SourceAnchor::NativeGlyphs { glyph_ids, .. } = &target.source else {
            panic!("expected native glyphs");
        };

        let new_spans = vec![
            RichSpan {
                text: "协议 v2.0：".to_string(),
                font_family: "Microsoft YaHei".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::rgb(20, 40, 90),
                bold: true,
                italic: false,
            },
            RichSpan {
                text: "合作周期延长至二十四个月（24 Months），保留全部字体子集。".to_string(),
                font_family: "SimSun".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            },
        ];
        let target_rect = RectPt::new(60.0, 90.0, 480.0, 150.0);
        let geom = ParagraphGeometry::from_page_rect(target_rect);
        let layout = shape_paragraph(
            &mut catalog,
            &new_spans,
            geom.local_bounds,
            1.38,
            TextAlignment::Left,
        );

        let viewport = PageViewportTransform {
            spec: PageBoxSpec {
                media_box: RectPt::new(0.0, 0.0, 595.0, 842.0),
                crop_box: None,
                rotation: PageRotation::Deg0,
                user_unit: 1.0,
            },
            page_origin_screen: ScreenPoint::new(0.0, 0.0),
            zoom: 1.0,
            pixels_per_point: 1.0,
        };

        let embedded =
            embed_shaped_paragraph(&mut doc, page_id, &catalog, &layout, &geom, &viewport).unwrap();
        rewrite_page_streams(
            &mut doc,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: glyph_ids.clone(),
                replacement_ops_user_space: embedded.operations_user_space,
                font_resources: embedded.font_resources,
            }],
        )
        .unwrap();

        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();
        assert!(
            pdf_bytes.len() < 400_000,
            "Subsetted PDF bloated to {} bytes!",
            pdf_bytes.len()
        );

        let reopened = Document::load_mem(&pdf_bytes).unwrap();
        let after_interp = interpret_page(&reopened, 0).unwrap();
        let extracted: String = after_interp
            .glyphs
            .iter()
            .map(|g| g.unicode.as_str())
            .collect();
        assert!(!extracted.contains("Legacy"));
        assert!(extracted.contains("协议"));
        assert!(extracted.contains("二十四个月"));
        assert!(extracted.contains("24"));
        assert!(extracted.contains("Months"));
        assert!(
            extracted.contains("SecondClauseUntouched")
                || extracted.contains("Second Clause Untouched")
        );
    }

    #[test]
    fn test_local_form_xobject_receives_subset_font_resources_and_valid_tag() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let f1 = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let form_ops = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![20.into(), 20.into()]),
                Operation::new("Tj", vec![Object::string_literal("FormOld")]),
                Operation::new("ET", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 250.into(), 80.into()],
                "Resources" => dictionary! { "Font" => dictionary! { "F1" => f1 } },
            },
            form_ops,
        ));
        let page_res = doc.add_object(dictionary! {
            "XObject" => dictionary! { "FmLocal" => form_id },
        });
        let page_ops = Content {
            operations: vec![
                Operation::new("q", vec![]),
                Operation::new(
                    "cm",
                    vec![1.into(), 0.into(), 0.into(), 1.into(), 60.into(), 680.into()],
                ),
                Operation::new("Do", vec![Object::Name(b"FmLocal".to_vec())]),
                Operation::new("Q", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let cid = doc.add_object(Stream::new(dictionary! {}, page_ops));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => page_res, "Contents" => cid,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1 },
            ),
        );
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();

        let (mut sess, _, _) = crate::rendering::open_pdf_session(
            crate::document::DocumentId(55),
            raw,
            None,
            LayoutGranularity::Paragraph,
        )
        .unwrap();
        let bid = sess.blocks_on_page(0)[0].id;
        let geom = sess.block(bid).unwrap().geometry;
        sess.commit_block_edit(
            bid,
            crate::document::BlockContent::Text {
                spans: vec![RichSpan {
                    text: "表单内嵌中文成功".to_string(),
                    font_family: "SimSun".to_string(),
                    font_size_pt: 14.0,
                    color: ColorRgba::rgb(180, 0, 0),
                    bold: false,
                    italic: false,
                }],
                line_height_factor: 1.3,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            geom,
            None,
        );
        let out_bytes = crate::export::materialize_revision(
            &sess,
            sess.current_revision(),
            &mut catalog,
            None,
        )
        .unwrap();

        // N1: Verify all subset BaseFont names use strictly 6 uppercase ASCII letters before '+'
        let reopened = Document::load_mem(&out_bytes).unwrap();
        for (_, obj) in &reopened.objects {
            if let Object::Dictionary(d) = obj {
                if let Ok(bf) = d.get(b"BaseFont").and_then(|o| o.as_name()) {
                    let s = String::from_utf8_lossy(bf);
                    if let Some((prefix, _)) = s.split_once('+') {
                        assert!(
                            prefix.len() == 6 && prefix.bytes().all(|b| b.is_ascii_uppercase()),
                            "N1 failure: malformed subset prefix `{prefix}` in BaseFont `{s}`"
                        );
                    }
                }
            }
        }

        // M3: Verify hayro actually renders the red CJK glyphs inside the Form XObject!
        let bmp =
            crate::rendering::PageRenderer::render_full_page_pdf_bytes(&out_bytes, 0, 72.0)
                .unwrap();
        let mut saw_red_form_glyph = false;
        for y in 110..160 {
            for x in 60..250 {
                let idx = ((y * bmp.width + x) * 4) as usize;
                if bmp.pixels[idx] > 120 && bmp.pixels[idx + 1] < 80 {
                    saw_red_form_glyph = true;
                    break;
                }
            }
        }
        assert!(
            saw_red_form_glyph,
            "M3 failure: subset font missing from cloned Form XObject local /Resources!"
        );
    }

    #[test]
    fn test_r2_missing_rare_glyph_rejected_and_decomposed_clusters_roundtrip() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);

        // 1. R2-M1: Unassigned Plane-2 / Private-Use character not present in any font MUST NOT
        // silently export as space ' ' or arbitrary GID 1!
        let mut empty_catalog = FontCatalog::empty();
        let missing_spans = vec![RichSpan {
            text: "姓名：生僻字测试".to_string(),
            font_family: "SimSun".to_string(),
            font_size_pt: 12.0,
            color: ColorRgba::BLACK,
            bold: false,
            italic: false,
        }];
        let geom = ParagraphGeometry::from_page_rect(RectPt::new(60.0, 100.0, 300.0, 140.0));
        let lay_missing = shape_paragraph(
            &mut empty_catalog,
            &missing_spans,
            geom.local_bounds,
            1.35,
            TextAlignment::Left,
        );
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => Dictionary::new(),
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1 },
            ),
        );
        let vp = PageViewportTransform {
            spec: PageBoxSpec {
                media_box: RectPt::new(0.0, 0.0, 595.0, 842.0),
                crop_box: None,
                rotation: PageRotation::Deg0,
                user_unit: 1.0,
            },
            page_origin_screen: ScreenPoint::new(0.0, 0.0),
            zoom: 1.0,
            pixels_per_point: 1.0,
        };
        let embed_res =
            embed_shaped_paragraph(&mut doc, page_id, &empty_catalog, &lay_missing, &geom, &vp);
        assert!(
            matches!(embed_res, Err(PdfCoreError::FontUnavailable(_))),
            "R2-M1/R3-N1 failure: missing glyph in controlled catalog did not fail with FontUnavailable!"
        );

        // 2. R2-M2: Decomposed accents & ligatures ("Cafe\u{0301} office e\u{0301}") extract exact Unicode!
        let cluster_text = "Cafe\u{0301} office e\u{0301}";
        let spans = vec![RichSpan {
            text: cluster_text.to_string(),
            font_family: "Arial".to_string(),
            font_size_pt: 12.0,
            color: ColorRgba::BLACK,
            bold: false,
            italic: false,
        }];
        let lay_cl = shape_paragraph(
            &mut catalog,
            &spans,
            geom.local_bounds,
            1.35,
            TextAlignment::Left,
        );
        let emb_cl =
            embed_shaped_paragraph(&mut doc, page_id, &catalog, &lay_cl, &geom, &vp).unwrap();
        let c_bytes = Content {
            operations: emb_cl.operations_user_space,
        }
        .encode()
        .unwrap();
        let cid = doc.add_object(Stream::new(Dictionary::new(), c_bytes));
        doc.get_dictionary_mut(page_id)
            .unwrap()
            .set("Contents", cid);
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);

        let ip = interpret_page(&doc, 0).unwrap();
        let extracted: String = ip.glyphs.iter().map(|g| g.unicode.as_str()).collect();
        assert_eq!(
            extracted, cluster_text,
            "R2-M2 failure: multi-glyph cluster extracted `{extracted}` instead of `{cluster_text}`"
        );
    }
}
