//! End-to-end regression suite for `v0.5.0` features:
//! - Structured diagnostics & preflight warnings API (`MissingResource`, `BlockedRemoteResource`,
//!   `InvalidImage`, `InvalidFont`, `ImportCycle`, `MissingFontFamily`, `AccessibilityIssue`,
//!   `BoxOverflow`) with deterministic ordering across repeated runs.
//! - Dual archival + accessibility PDF profiles (`PdfA2aUa1`, `PdfA3aUa1` with Factur-X XML)
//!   and native PDF `/PageLabels` emission for Roman front-matter + decimal body (`counter-reset: page`).
//! - CSS Values & Units Level 4 (`pc`, `Q`, `ch`, `ex`, `lh`, `rlh`, `vw`, `vh`, `vmin`, `vmax`)
//!   standalone and inside `calc()` / `min()` / `max()` / `clamp()`.
//! - Intrinsic sizing keywords (`min-content`, `max-content`, `fit-content`), `object-position`
//!   with `object-fit: cover | contain`, and `background-clip: border-box | padding-box | content-box`.

use std::sync::Arc;

use pagedom::{
    DiagnosticCode, DiagnosticSeverity, Document, Engine, MemoryResourceLoader, PdfAttachment,
    PdfDateTime, PdfStandard, RenderOptions,
};
use pagedom_layout::FragmentKind;
use pagedom_paint::{DrawCommand, paint_document};

fn minimal_1x1_png() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0xFC,
        0xCF, 0xC0, 0x50, 0x0F, 0x00, 0x04, 0x85, 0x01, 0x80, 0x84, 0xA9, 0x8C, 0x21, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

#[test]
fn diagnostics_collect_resources_cycles_fonts_a11y_overflow_deterministically() {
    let mem = MemoryResourceLoader::new()
        .with_resource(
            "a.css",
            b"@import 'b.css'; body { font-family: 'DefinitelyMissingPagedomFont', sans-serif; }"
                .to_vec(),
        )
        .with_resource("b.css", b"@import 'a.css'; p { margin: 0; }".to_vec())
        .with_resource("bad.png", b"not-a-valid-png".to_vec())
        .with_resource("bad.woff2", b"wOF2badfontdata".to_vec());

    let html = r#"<!doctype html>
<html>
<head>
  <link rel="stylesheet" href="a.css">
  <link rel="stylesheet" href="missing.css">
  <link rel="stylesheet" href="https://cdn.example.test/remote.css">
  <link rel="attachment" href="missing.xml">
  <style>
    @page { size: 220pt 180pt; margin: 20pt; }
    @font-face { font-family: 'BrokenFace'; src: url('bad.woff2'); }
    .wide { width: 400pt; height: 20pt; background: #eee; white-space: nowrap; }
  </style>
</head>
<body>
  <h1>Heading One</h1>
  <h3>Skipped Level Three</h3>
  <img src="missing.png">
  <img src="https://cdn.example.test/remote.png" alt="Remote image">
  <img src="bad.png" alt="Corrupt image">
  <div class="wide">Overflowing unwrapped text line that definitely exceeds the 180pt printable width on this tiny page</div>
</body>
</html>"#;

    let engine = Engine::new();
    let opts = RenderOptions {
        resource_loader: Some(Arc::new(mem)),
        ..RenderOptions::default()
    };

    let out1 = engine.render_html_with_diagnostics(html, &opts).unwrap();
    let out2 = engine.render_html_with_diagnostics(html, &opts).unwrap();
    assert_eq!(out1.pdf, out2.pdf, "PDF bytes must be deterministic");
    assert_eq!(
        out1.diagnostics, out2.diagnostics,
        "diagnostics must be strictly deterministic across runs"
    );

    let has_code = |code: DiagnosticCode| out1.diagnostics.iter().any(|d| d.code == code);
    assert!(
        has_code(DiagnosticCode::MissingResource),
        "expected MissingResource in {:?}",
        out1.diagnostics
    );
    assert!(
        has_code(DiagnosticCode::BlockedRemoteResource),
        "expected BlockedRemoteResource in {:?}",
        out1.diagnostics
    );
    assert!(
        has_code(DiagnosticCode::ImportCycle),
        "expected ImportCycle in {:?}",
        out1.diagnostics
    );
    assert!(
        has_code(DiagnosticCode::InvalidImage),
        "expected InvalidImage in {:?}",
        out1.diagnostics
    );
    assert!(
        has_code(DiagnosticCode::InvalidFont),
        "expected InvalidFont in {:?}",
        out1.diagnostics
    );
    assert!(
        has_code(DiagnosticCode::MissingFontFamily),
        "expected MissingFontFamily in {:?}",
        out1.diagnostics
    );
    assert!(
        has_code(DiagnosticCode::AccessibilityIssue),
        "expected AccessibilityIssue in {:?}",
        out1.diagnostics
    );
    assert!(
        out1.diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::BoxOverflow && d.page == Some(1)),
        "expected BoxOverflow on page 1 in {:?}",
        out1.diagnostics
    );
    assert!(
        out1.diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error),
        "expected Error severity for cycles/corrupt assets"
    );

    // Document slicing & merging preserve diagnostics cleanly.
    let doc = engine.render_document_with(html, &opts).unwrap();
    assert_eq!(doc.diagnostics(), out1.diagnostics.as_slice());
    let sliced = doc.slice_pages(&[0]).unwrap();
    assert_ne!(sliced.diagnostics(), []);
    let merged = Document::merge(&[&doc, &sliced]).unwrap();
    assert_ne!(merged.diagnostics(), []);
}

#[test]
fn dual_pdf_a2a_ua1_and_pdf_a3a_ua1_with_factur_x_and_page_labels() {
    assert_eq!(
        PdfStandard::parse("pdf/a-2a+ua-1"),
        Some(PdfStandard::PdfA2aUa1)
    );
    assert_eq!(
        PdfStandard::parse("pdf/a-2a+pdf/ua-1"),
        Some(PdfStandard::PdfA2aUa1)
    );
    assert_eq!(
        PdfStandard::parse("pdfa2a+ua1"),
        Some(PdfStandard::PdfA2aUa1)
    );
    assert_eq!(
        PdfStandard::parse("pdf/a-3a+ua-1"),
        Some(PdfStandard::PdfA3aUa1)
    );
    assert_eq!(
        PdfStandard::parse("pdf/a-3a+pdf/ua-1"),
        Some(PdfStandard::PdfA3aUa1)
    );
    assert_eq!(
        PdfStandard::parse("pdfa3a+ua1"),
        Some(PdfStandard::PdfA3aUa1)
    );
    assert!(PdfStandard::PdfA2aUa1.enables_tagging());
    assert!(PdfStandard::PdfA2aUa1.is_pdf_a());
    assert!(PdfStandard::PdfA3aUa1.enables_tagging());
    assert!(PdfStandard::PdfA3aUa1.is_pdf_a());

    let html = r#"<!doctype html>
<html lang="en">
<head>
  <title>Dual Conformance Invoice &amp; Report</title>
  <style>
    @page { size: a4; margin: 48pt; @bottom-center { content: counter(page); } }
    @page front { @bottom-center { content: counter(page, lower-roman); } }
    @page body { counter-reset: page 1; @bottom-center { content: counter(page, decimal); } }
    .front { page: front; }
    .body { page: body; break-before: page; }
  </style>
</head>
<body>
  <section class="front"><h1>Executive Summary</h1><p>Roman front matter.</p></section>
  <section class="body"><h1>Invoice Body</h1><p>Decimal body page 1.</p></section>
</body>
</html>"#;

    let engine = Engine::new();
    let opts_2a = RenderOptions {
        pdf_standard: PdfStandard::PdfA2aUa1,
        creation_date: Some(PdfDateTime::utc(2026, 12, 26, 10, 0, 0)),
        ..RenderOptions::default()
    };
    let pdf_2a_1 = engine.render_html_with(html, &opts_2a).unwrap();
    let pdf_2a_2 = engine.render_html_with(html, &opts_2a).unwrap();
    assert_eq!(
        pdf_2a_1, pdf_2a_2,
        "PdfA2aUa1 must be byte-for-byte deterministic"
    );
    let text_2a = String::from_utf8_lossy(&pdf_2a_1);
    assert!(
        text_2a.contains("/PageLabels"),
        "expected /PageLabels dictionary in PDF with Roman front matter"
    );
    assert!(text_2a.contains("/StructTreeRoot"));

    let opts_3a = RenderOptions {
        pdf_standard: PdfStandard::PdfA3aUa1,
        creation_date: Some(PdfDateTime::utc(2026, 12, 26, 10, 0, 0)),
        attachments: vec![PdfAttachment::factur_x(
            b"<?xml version='1.0'?><CrossIndustryInvoice/>".to_vec(),
        )],
        ..RenderOptions::default()
    };
    let pdf_3a = engine.render_html_with(html, &opts_3a).unwrap();
    let text_3a = String::from_utf8_lossy(&pdf_3a);
    assert!(text_3a.contains("/EmbeddedFiles"));
    assert!(text_3a.contains("/PageLabels"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn css_units_level4_and_intrinsic_sizing_and_object_position_and_bg_clip() {
    let png_b64 = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(minimal_1x1_png())
    };
    // Page content box = 400 - 40 = 360pt wide, 300 - 40 = 260pt tall:
    //   1vw = 3.6pt, 1vh = 2.6pt, 1vmin = 2.6pt, 1vmax = 3.6pt.
    // html: font-size 10pt, line-height 2 => 1rlh = 20pt.
    // .units: font-size 12pt, line-height 2.5 => 1lh = 30pt, 1ch = 6pt, 1ex = 6pt, 1pc = 12pt.
    //   width = calc(2pc + 10vw + 1lh + 1rlh) = 24 + 36 + 30 + 20 = 110pt (border-box).
    //   height = calc(10vh + 10vmin + 5vmax) = 26 + 26 + 18 = 70pt (border-box).
    let html = format!(
        r#"<!doctype html>
<html lang="en" style="font-size: 10pt; line-height: 2;">
<head>
  <title>v0.5.0 CSS Features</title>
  <style>
    @page {{ size: 400pt 300pt; margin: 20pt; }}
    body {{ margin: 0; font-size: 12pt; line-height: 1.5; }}
    .units {{
      box-sizing: border-box;
      font-size: 12pt;
      line-height: 2.5;
      width: calc(2pc + 10vw + 1lh + 1rlh);
      height: calc(10vh + 10vmin + 5vmax);
      background: #e2e8f0;
      padding: 6pt;
      border: 4pt solid #0f172a;
      background-clip: padding-box;
    }}
    .extra-units {{
      box-sizing: border-box;
      font-size: 10pt;
      width: calc(4Q + 2ch + 2ex);
      height: clamp(10pt, 5vh, 40pt);
      background: #cbd5e1;
    }}
    .clip-content {{
      box-sizing: border-box;
      width: 120pt;
      height: 30pt;
      padding: 6pt;
      border: 4pt solid #0f172a;
      background: linear-gradient(90deg, #ff0000, #0000ff);
      background-clip: content-box;
    }}
    .min-bare {{ width: min-content; padding: 0; border: 0; margin: 0; background: #fef3c7; }}
    .min-padded {{ width: min-content; padding: 10pt; border: 2pt solid #111; margin: 0; background: #fde68a; }}
    .min-margin {{ width: min-content; padding: 10pt; border: 2pt solid #111; margin: 15pt; background: #fcd34d; }}
    .max-c {{ width: max-content; background: #dbeafe; }}
    .fit-c {{ width: fit-content; background: #dcfce7; }}
    .obj-left {{
      display: block;
      width: 80pt;
      height: 40pt;
      object-fit: contain;
      object-position: left top;
    }}
    .obj-right {{
      display: block;
      width: 80pt;
      height: 40pt;
      object-fit: contain;
      object-position: 100% 0%;
    }}
  </style>
</head>
<body>
  <div class="units">Units</div>
  <div class="extra-units">Q</div>
  <div class="clip-content">Clip</div>
  <div class="min-bare">Alpha Supercalifragilistic</div>
  <div class="min-padded">Alpha Supercalifragilistic</div>
  <div class="min-margin">Alpha Supercalifragilistic</div>
  <div class="max-c">Alpha Supercalifragilistic</div>
  <div class="fit-c">Alpha Supercalifragilistic</div>
  <img class="obj-left" src="data:image/png;base64,{png_b64}" alt="left">
  <img class="obj-right" src="data:image/png;base64,{png_b64}" alt="right">
</body>
</html>"#
    );

    let engine = Engine::new();
    let pdf1 = engine.render_html(&html).unwrap();
    let pdf2 = engine.render_html(&html).unwrap();
    assert!(pdf1.starts_with(b"%PDF-1."));
    assert_eq!(pdf1, pdf2, "v0.5.0 CSS feature PDF must be deterministic");

    let layout = engine
        .layout_html_with(&html, &RenderOptions::default())
        .unwrap();
    let all_boxes: Vec<pagedom::Rect> = layout
        .pages
        .iter()
        .flat_map(|p| p.fragments.iter())
        .filter(|f| matches!(f.kind, FragmentKind::Box { .. }))
        .map(|f| f.rect)
        .collect();

    // 1. Verify exact @page-relative vw/vh/vmin/vmax + lh/rlh/pc calculation:
    //    .units box must be 110pt × 70pt (NOT hardcoded A4 vw/vh or 1.2x lh).
    let units_box = all_boxes[0];
    assert!(
        (units_box.width.raw() - 110.0).abs() < 0.5,
        "expected .units width 110.0pt (2pc+10vw+1lh+1rlh), got {}",
        units_box.width.raw()
    );
    assert!(
        (units_box.height.raw() - 70.0).abs() < 0.5,
        "expected .units height 70.0pt (10vh+10vmin+5vmax), got {}",
        units_box.height.raw()
    );

    // 2. Verify Q + ch + ex + clamp(10pt, 5vh=13pt, 40pt):
    //    4Q = 2.8346pt, 2ch = 10pt, 2ex = 10pt => 22.8346pt wide, 13.0pt tall.
    let extra_box = all_boxes[1];
    let expected_extra_w = 4.0 * (72.0 / 101.6) + 20.0;
    assert!(
        (extra_box.width.raw() - expected_extra_w).abs() < 0.5,
        "expected .extra-units width {expected_extra_w:.2}pt, got {}",
        extra_box.width.raw()
    );
    assert!(
        (extra_box.height.raw() - 13.0).abs() < 0.5,
        "expected .extra-units height 13.0pt (5vh of 260pt), got {}",
        extra_box.height.raw()
    );

    // 3. Verify intrinsic sizing without double-counting padding/borders or margin:
    //    all_boxes[2] = .clip-content, [3] = .min-bare, [4] = .min-padded, [5] = .min-margin, [6] = .max-c
    let min_bare = all_boxes[3];
    let min_padded = all_boxes[4];
    let min_margin = all_boxes[5];
    let max_c = all_boxes[6];
    let chrome_diff = min_padded.width.raw() - min_bare.width.raw();
    assert!(
        (chrome_diff - 24.0).abs() < 0.5,
        "min-content padding+border must add 24pt (not double-counted 48pt), got {chrome_diff:.2}pt"
    );
    assert!(
        (min_margin.width.raw() - min_padded.width.raw()).abs() < 0.5,
        "margin must not inflate min-content border-box width: padded={} vs margin={}",
        min_padded.width.raw(),
        min_margin.width.raw()
    );
    assert!(
        min_bare.width.raw() + 5.0 < max_c.width.raw(),
        "expected min-content ({}) < max-content ({})",
        min_bare.width.raw(),
        max_c.width.raw()
    );

    // 4. Verify object-position shifts contained 1:1 image inside 80x40 box by +40pt horizontally:
    let images: Vec<pagedom::Rect> = layout
        .pages
        .iter()
        .flat_map(|p| p.fragments.iter())
        .filter(|f| matches!(f.kind, FragmentKind::Image { .. }))
        .map(|f| f.rect)
        .collect();
    assert_eq!(images.len(), 2, "expected 2 image fragments");
    let shift_x = images[1].x.raw() - images[0].x.raw();
    assert!(
        (shift_x - 40.0).abs() < 0.5,
        "expected object-position: 100% 0% to shift 40x40 image by +40pt in 80x40 box, got {shift_x:.2}pt"
    );

    // 5. Verify background-clip: padding-box (inset 4pt) and content-box (inset 10pt) emit exact PushClip rects:
    let painted = paint_document(&layout);
    let clips: Vec<pagedom::Rect> = painted
        .iter()
        .flat_map(|p| p.commands.iter())
        .filter_map(|cmd| match cmd {
            DrawCommand::PushClip { rect, .. } => Some(*rect),
            _ => None,
        })
        .collect();
    assert!(
        clips
            .iter()
            .any(|r| (r.width.raw() - 102.0).abs() < 0.5 && (r.height.raw() - 62.0).abs() < 0.5),
        "expected padding-box background-clip rect 102x62 (110x70 inset by 4pt border), got {clips:?}"
    );
    assert!(
        clips
            .iter()
            .any(|r| (r.width.raw() - 100.0).abs() < 0.5 && (r.height.raw() - 10.0).abs() < 0.5),
        "expected content-box background-clip rect 100x10 (120x30 inset by 4pt border + 6pt padding), got {clips:?}"
    );
}

#[test]
fn fallback_font_stack_does_not_emit_false_positive_missing_font_warning() {
    let html = r#"<!doctype html>
<html lang="en">
<head>
  <title>Font Stack Test</title>
  <style>
    body { font-family: 'DefinitelyNonExistentFontA', Arial, 'DejaVu Sans', 'Liberation Sans', sans-serif; }
  </style>
</head>
<body><p>Fallback stack test</p></body>
</html>"#;

    let engine = Engine::new();
    let out = engine
        .render_html_with_diagnostics(html, &RenderOptions::default())
        .unwrap();
    // On hosts with Arial, DejaVu Sans, or Liberation Sans installed, the fallback stack
    // resolves cleanly without a false-positive MissingFontFamily warning.
    let missing: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.code == DiagnosticCode::MissingFontFamily)
        .collect();
    assert!(
        missing.is_empty(),
        "expected no MissingFontFamily warning when a fallback family in the stack exists, got {missing:?}"
    );
}
