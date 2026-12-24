use std::io::Write;

use flate2::write::ZlibEncoder;
use flate2::Compression;
use image::{Rgb, RgbImage, RgbaImage};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};
use pdf_core::document::{ColorRgba, RichSpan, TextAlignment};
use pdf_core::geometry::{
    PageBoxSpec, PageRotation, PageViewportTransform, ParagraphGeometry, RectPt, ScreenPoint,
};
use pdf_core::scan::rasterize_layout_to_rgba;
use pdf_core::typography::{embed_shaped_paragraph, shape_paragraph, FontCatalog};

fn default_a4_viewport() -> PageViewportTransform {
    PageViewportTransform {
        spec: PageBoxSpec {
            media_box: RectPt::new(0.0, 0.0, 595.0, 842.0),
            crop_box: None,
            rotation: PageRotation::Deg0,
            user_unit: 1.0,
        },
        page_origin_screen: ScreenPoint::new(0.0, 0.0),
        zoom: 1.0,
        pixels_per_point: 1.0,
    }
}

fn append_paragraph_to_ops(
    doc: &mut Document,
    page_id: ObjectId,
    catalog: &mut FontCatalog,
    ops: &mut Vec<Operation>,
    rect: RectPt,
    spans: Vec<RichSpan>,
    align: TextAlignment,
) {
    let geom = ParagraphGeometry::from_page_rect(rect);
    let layout = shape_paragraph(catalog, &spans, geom.local_bounds, 1.38, align);
    let vp = default_a4_viewport();
    if let Ok(embedded) = embed_shaped_paragraph(doc, page_id, catalog, &layout, &geom, &vp) {
        ops.extend(embedded.operations_user_space);
    }
}

/// Builds a rich 2-page Chinese + English vector PDF (`技术服务与软件定制合同`)
/// featuring a colored card banner, inline rich-text spans, and a vector-bordered two-column table.
pub fn generate_electronic_contract_sample(catalog: &mut FontCatalog) -> Vec<u8> {
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();

    // --- Page 1 ---
    let page1_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => Dictionary::new(),
    });

    let mut ops1 = vec![
        // Soft blue-tinted header card (`y_pdf = 842 - 115 = 727..795`)
        Operation::new("q", vec![]),
        Operation::new("rg", vec![0.92.into(), 0.96.into(), 1.00.into()]),
        Operation::new("re", vec![48.into(), 724.into(), 499.into(), 72.into()]),
        Operation::new("f", vec![]),
        Operation::new("Q", vec![]),
        // Two-column vector table borders (`y_page = 340..420` -> `y_pdf = 422..502`)
        Operation::new("q", vec![]),
        Operation::new("RG", vec![0.75.into(), 0.80.into(), 0.88.into()]),
        Operation::new("w", vec![1.0.into()]),
        Operation::new("re", vec![56.into(), 422.into(), 483.into(), 80.into()]),
        Operation::new("S", vec![]),
        Operation::new("m", vec![297.5.into(), 422.into()]),
        Operation::new("l", vec![297.5.into(), 502.into()]),
        Operation::new("S", vec![]),
        Operation::new("Q", vec![]),
    ];

    append_paragraph_to_ops(
        &mut doc,
        page1_id,
        catalog,
        &mut ops1,
        RectPt::new(64.0, 58.0, 530.0, 92.0),
        vec![RichSpan {
            text: "技术服务与软件定制合同".to_string(),
            font_family: "Microsoft YaHei".to_string(),
            font_size_pt: 20.0,
            color: ColorRgba::rgb(15, 35, 75),
            bold: true,
            italic: false,
        }],
        TextAlignment::Left,
    );

    append_paragraph_to_ops(
        &mut doc,
        page1_id,
        catalog,
        &mut ops1,
        RectPt::new(64.0, 92.0, 530.0, 114.0),
        vec![RichSpan {
            text: "合同编号：AGY-2026-CN-089    签约地点：上海".to_string(),
            font_family: "Microsoft YaHei".to_string(),
            font_size_pt: 10.5,
            color: ColorRgba::rgb(70, 90, 120),
            bold: false,
            italic: false,
        }],
        TextAlignment::Left,
    );

    append_paragraph_to_ops(
        &mut doc,
        page1_id,
        catalog,
        &mut ops1,
        RectPt::new(56.0, 148.0, 538.0, 220.0),
        vec![RichSpan {
            text: "第一条 项目范围：乙方负责为甲方定制开发纯本地双引擎 PDF 排版与扫描件修复桌面软件。项目总服务周期暂定为十二个月，支持完全离线运行。".to_string(),
            font_family: "SimSun".to_string(),
            font_size_pt: 12.0,
            color: ColorRgba::rgb(20, 24, 30),
            bold: false,
            italic: false,
        }],
        TextAlignment::Left,
    );

    append_paragraph_to_ops(
        &mut doc,
        page1_id,
        catalog,
        &mut ops1,
        RectPt::new(56.0, 240.0, 538.0, 312.0),
        vec![
            RichSpan {
                text: "第二条 费用与结算：本合同研发总费用为人民币 ".to_string(),
                font_family: "SimSun".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::rgb(20, 24, 30),
                bold: false,
                italic: false,
            },
            RichSpan {
                text: "叁拾陆万元整 (RMB 360,000.00)".to_string(),
                font_family: "Microsoft YaHei".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::rgb(25, 80, 185),
                bold: true,
                italic: false,
            },
            RichSpan {
                text: "，验收合格后十五个工作日内一次性结清。".to_string(),
                font_family: "SimSun".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::rgb(20, 24, 30),
                bold: false,
                italic: false,
            },
        ],
        TextAlignment::Left,
    );

    // Table left cell & right cell (separated by vertical vector barrier at x = 297.5!)
    append_paragraph_to_ops(
        &mut doc,
        page1_id,
        catalog,
        &mut ops1,
        RectPt::new(68.0, 354.0, 284.0, 408.0),
        vec![RichSpan {
            text: "甲方代表：张明远\n联系电话：021-68881024".to_string(),
            font_family: "SimSun".to_string(),
            font_size_pt: 11.5,
            color: ColorRgba::rgb(25, 28, 34),
            bold: false,
            italic: false,
        }],
        TextAlignment::Left,
    );
    append_paragraph_to_ops(
        &mut doc,
        page1_id,
        catalog,
        &mut ops1,
        RectPt::new(310.0, 354.0, 526.0, 408.0),
        vec![RichSpan {
            text: "乙方代表：林书涵\n电子邮箱：dev@local-rust.cn".to_string(),
            font_family: "SimSun".to_string(),
            font_size_pt: 11.5,
            color: ColorRgba::rgb(25, 28, 34),
            bold: false,
            italic: false,
        }],
        TextAlignment::Left,
    );

    let c1_bytes = Content { operations: ops1 }.encode().unwrap();
    let c1_id = doc.add_object(Stream::new(Dictionary::new(), c1_bytes));
    doc.get_dictionary_mut(page1_id)
        .unwrap()
        .set("Contents", c1_id);

    // --- Page 2 ---
    let page2_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => Dictionary::new(),
    });
    let mut ops2 = Vec::new();
    append_paragraph_to_ops(
        &mut doc,
        page2_id,
        catalog,
        &mut ops2,
        RectPt::new(56.0, 72.0, 538.0, 150.0),
        vec![RichSpan {
            text: "第三条 保密与数据安全：所有 PDF 解析、字形重排与 OCR 识别均在用户本机离线内存执行，绝不通过任何网络接口外传文档。".to_string(),
            font_family: "SimSun".to_string(),
            font_size_pt: 12.0,
            color: ColorRgba::rgb(20, 24, 30),
            bold: false,
            italic: false,
        }],
        TextAlignment::Left,
    );
    append_paragraph_to_ops(
        &mut doc,
        page2_id,
        catalog,
        &mut ops2,
        RectPt::new(56.0, 175.0, 538.0, 220.0),
        vec![RichSpan {
            text: "签署日期：2026 年 12 月 24 日".to_string(),
            font_family: "SimSun".to_string(),
            font_size_pt: 12.0,
            color: ColorRgba::rgb(20, 24, 30),
            bold: false,
            italic: false,
        }],
        TextAlignment::Left,
    );
    let c2_bytes = Content { operations: ops2 }.encode().unwrap();
    let c2_id = doc.add_object(Stream::new(Dictionary::new(), c2_bytes));
    doc.get_dictionary_mut(page2_id)
        .unwrap()
        .set("Contents", c2_id);

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page1_id.into(), page2_id.into()],
            "Count" => 2,
        }),
    );
    let cat_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", cat_id);

    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn blend_rgba_onto_rgb(dst: &mut RgbImage, src: &RgbaImage, ox: u32, oy: u32) {
    for y in 0..src.height() {
        for x in 0..src.width() {
            let px = ox + x;
            let py = oy + y;
            if px < dst.width() && py < dst.height() {
                let sp = src.get_pixel(x, y).0;
                let a = sp[3] as f32 / 255.0;
                if a > 0.002 {
                    let dp = dst.get_pixel(px, py).0;
                    let r = (dp[0] as f32 * (1.0 - a) + sp[0] as f32 * a).round() as u8;
                    let g = (dp[1] as f32 * (1.0 - a) + sp[1] as f32 * a).round() as u8;
                    let b = (dp[2] as f32 * (1.0 - a) + sp[2] as f32 * a).round() as u8;
                    dst.put_pixel(px, py, Rgb([r, g, b]));
                }
            }
        }
    }
}

/// Builds a warm grainy scanned PDF (`房屋租赁补充协议`) backed by a 150-DPI `/FlateDecode`
/// raster `/Image` XObject with paper grain and ruled signature lines for testing offline OCR & Telea repair.
pub fn generate_scanned_agreement_sample(catalog: &mut FontCatalog) -> Vec<u8> {
    let w = 1240u32;
    let h = 1754u32;
    let dpi = 150.0f64;
    let scale = dpi / 72.0;

    let mut page_rgb = RgbImage::new(w, h);
    let mut rng = 0x2026_1224_CAFE_BEEFu64;
    for y in 0..h {
        for x in 0..w {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let grain = (((rng >> 34) as i32 % 9) - 4) as f32;
            let vignette =
                245.0 - (x as f32 / w as f32) * 8.0 - (y as f32 / h as f32) * 6.0 + grain;
            let r = (vignette + 3.0).clamp(0.0, 255.0) as u8;
            let g = (vignette + 1.0).clamp(0.0, 255.0) as u8;
            let b = (vignette - 6.0).clamp(0.0, 255.0) as u8;
            page_rgb.put_pixel(x, y, Rgb([r, g, b]));
        }
    }

    // Draw a realistic ruled horizontal signature underline (`y_pt = 292`)
    let line_y_px = (292.0 * scale) as u32;
    for dy in 0..2 {
        for x in (60.0 * scale) as u32..(520.0 * scale) as u32 {
            if x < w && line_y_px + dy < h {
                page_rgb.put_pixel(x, line_y_px + dy, Rgb([85, 86, 92]));
            }
        }
    }

    let paint_line = |img: &mut RgbImage,
                      cat: &mut FontCatalog,
                      x_pt: f64,
                      y_pt: f64,
                      w_pt: f64,
                      txt: &str,
                      size_pt: f64,
                      bold: bool| {
        let spans = vec![RichSpan {
            text: txt.to_string(),
            font_family: "SimSun".to_string(),
            font_size_pt: size_pt,
            color: ColorRgba::rgb(36, 38, 44),
            bold,
            italic: false,
        }];
        let lay = shape_paragraph(
            cat,
            &spans,
            RectPt::new(0.0, 0.0, w_pt, size_pt * 3.0),
            1.35,
            TextAlignment::Left,
        );
        let rgba = rasterize_layout_to_rgba(cat, &lay, dpi, 0.45, 77);
        blend_rgba_onto_rgb(img, &rgba, (x_pt * scale) as u32, (y_pt * scale) as u32);
    };

    paint_line(
        &mut page_rgb,
        catalog,
        64.0,
        68.0,
        460.0,
        "房屋租赁补充协议 SCAN-2026",
        19.0,
        true,
    );
    paint_line(
        &mut page_rgb,
        catalog,
        64.0,
        132.0,
        470.0,
        "一、月租金标准调整为人民币捌仟伍佰元整，按季度支付。",
        13.5,
        false,
    );
    paint_line(
        &mut page_rgb,
        catalog,
        64.0,
        186.0,
        470.0,
        "二、租期顺延至二零二八年十二月三十一日止，押金保持不变。",
        13.5,
        false,
    );
    paint_line(
        &mut page_rgb,
        catalog,
        64.0,
        266.0,
        450.0,
        "承租方签章：李泽楷    日期：2026-12-24",
        13.0,
        false,
    );

    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(page_rgb.as_raw()).unwrap();
    let flate = z.finish().unwrap();

    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let im_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => w as i64,
            "Height" => h as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
            "Filter" => "FlateDecode",
        },
        flate,
    ));
    let res_id = doc.add_object(dictionary! {
        "XObject" => dictionary! { "ImScan0" => im_id },
    });
    let ops = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![595.into(), 0.into(), 0.into(), 842.into(), 0.into(), 0.into()],
            ),
            Operation::new("Do", vec![Object::Name(b"ImScan0".to_vec())]),
            Operation::new("Q", vec![]),
        ],
    }
    .encode()
    .unwrap();
    let cid = doc.add_object(Stream::new(Dictionary::new(), ops));
    let pid = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => res_id,
        "Contents" => cid,
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![pid.into()],
            "Count" => 1,
        }),
    );
    let cat = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", cat);

    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}
