//! End-to-end integration & determinism suite for `v0.7.0` features:
//! - Pillar 1: `:has()` relational pseudo-class, Selectors Level 4 attribute operators (`~=`, `|=`,
//!   `^=`, `$=`, `*=`, `i`/`s` flags), and `@supports selector(...)`.
//! - Pillar 2: CSS Container Queries (`@container`, `container-type`, `container-name`, `container`,
//!   range syntax, named containers, grid/flex containers, and nested containers).
//! - Pillar 3: CSS Grid `grid-template-areas` / `grid-area` and full CSS Logical Properties Level 1
//!   (`inline-size`/`block-size`, `margin/padding/inset/border-inline/block`, logical border radii).
//! - Pillar 4: Inline `<svg>` CSS integration (`currentColor`, `font-size`, `var(--*)`, stylesheet
//!   `fill`/`stroke`/`stroke-width`/`fill-opacity`/`stroke-opacity`, and `<svg><image href>` via
//!   `ResourceLoader`).
//! - Pillar 5: `empty-cells: hide`, `line-clamp` / `-webkit-line-clamp` (with `display: -webkit-box`),
//!   and `background-origin: border-box | padding-box | content-box`.

use std::sync::Arc;

use pagedom::{
    DiagnosticCode, Engine, MemoryResourceLoader, PdfDateTime, PdfStandard, RenderOptions,
};
use pagedom_css::{BackgroundOrigin, Color, EmptyCells, PageStyle, Pt, parse_stylesheet};
use pagedom_dom::Document;
use pagedom_layout::{FontContext, FragmentKind, ImageSource, layout_document};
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

fn layout_html(html: &str) -> pagedom_layout::LayoutDocument {
    let doc = Document::parse_html(html).expect("html parse");
    let mut sheet = pagedom_css::Stylesheet::default();
    for css in doc.style_sheets() {
        pagedom_css::parser::parse_stylesheet_into(&css, &mut sheet);
    }
    let style_tree = pagedom_css::resolve_styles(&doc, &sheet, PageStyle::default());
    let mut font_cx = FontContext::new();
    layout_document(&doc, &style_tree, &mut font_cx, 100).expect("layout")
}

#[test]
fn has_attribute_operators_and_supports_selector_end_to_end() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>Selectors Level 4</title>
          <style>
            @supports selector(:has(*)) {
              .card:has(> .badge) { background-color: #dbeafe; }
              .card:not(:has(> .badge)) { background-color: #f3f4f6; }
              a[href^="https://"][href$=".pdf" i] { color: #16a34a; }
              span[data-tags~="urgent"] { color: #dc2626; }
              p[lang|="en" i] { color: #2563eb; }
              div[class*="col-"] { padding-left: 12pt; }
            }
            @supports selector(:nonexistent-pseudo) {
              .card { background-color: #ff00ff !important; }
            }
          </style>
        </head>
        <body>
          <div id="c1" class="card col-6"><span class="badge" data-tags="alpha urgent">New</span></div>
          <div id="c2" class="card"><p id="p1" lang="EN-US">English</p></div>
          <a id="a1" href="https://example.org/Spec.PDF">Download</a>
        </body>
        </html>
    "#;

    let doc = Document::parse_html(html).unwrap();
    let mut sheet = pagedom_css::Stylesheet::default();
    for css in doc.style_sheets() {
        pagedom_css::parser::parse_stylesheet_into(&css, &mut sheet);
    }
    let tree = pagedom_css::resolve_styles(&doc, &sheet, PageStyle::default());
    let by_id = |id: &str| {
        doc.descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| e.id() == Some(id)))
            .unwrap()
    };

    assert_eq!(
        tree.get(by_id("c1")).background_color,
        Color::rgb(0xdb, 0xea, 0xfe)
    );
    assert_eq!(tree.get(by_id("c1")).padding.left, Pt(12.0));
    assert_eq!(
        tree.get(by_id("c2")).background_color,
        Color::rgb(0xf3, 0xf4, 0xf6)
    );
    assert_eq!(tree.get(by_id("p1")).color, Color::rgb(0x25, 0x63, 0xeb));
    assert_eq!(tree.get(by_id("a1")).color, Color::rgb(0x16, 0xa3, 0x4a));

    let pdf = Engine::new().render_html(html).expect("pdf");
    assert!(pdf.starts_with(b"%PDF-"));
}

#[test]
fn container_queries_adapt_components_in_grid_and_nested_containers() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>Container Queries</title>
          <style>
            @page { size: 500pt 400pt; margin: 20pt; }
            .grid { display: grid; grid-template-columns: 140pt 300pt; gap: 20pt; }
            .slot { container: card / inline-size; }
            .widget { height: 20pt; background-color: #cccccc; }
            @container card (min-width: 250pt) {
              .widget { height: 60pt; background-color: #22c55e; }
            }
            @container card (width < 200pt) {
              .widget { height: 30pt; background-color: #ef4444; }
            }
            /* Nested container: outer widens inner only when outer >= 400pt */
            .outer { container-type: inline-size; width: 420pt; }
            .inner { container-type: inline-size; width: 100pt; }
            @container (inline-size >= 400pt) {
              .inner { width: 320pt; }
            }
            .deep { height: 10pt; background-color: #111111; }
            @container (250pt <= width <= 350pt) {
              .deep { height: 45pt; background-color: #3b82f6; }
            }
          </style>
        </head>
        <body>
          <div class="grid">
            <div class="slot"><div class="widget">Narrow</div></div>
            <div class="slot"><div class="widget">Wide</div></div>
          </div>
          <div class="outer">
            <div class="inner"><div class="deep">Nested</div></div>
          </div>
        </body>
        </html>
    "#;

    let layout = layout_html(html);
    let boxes: Vec<(Color, f32)> = layout.pages[0]
        .fragments
        .iter()
        .filter_map(|f| match &f.kind {
            FragmentKind::Box { background, .. } if background.a > 0 => {
                Some((*background, f.rect.height.raw()))
            }
            _ => None,
        })
        .collect();

    // Narrow slot (< 200pt) -> red, 30pt tall.
    assert!(
        boxes
            .iter()
            .any(|&(c, h)| c == Color::rgb(0xef, 0x44, 0x44) && (h - 30.0).abs() < 1.0),
        "expected narrow container red 30pt box, got {boxes:?}"
    );
    // Wide slot (>= 250pt) -> green, 60pt tall.
    assert!(
        boxes
            .iter()
            .any(|&(c, h)| c == Color::rgb(0x22, 0xc5, 0x5e) && (h - 60.0).abs() < 1.0),
        "expected wide container green 60pt box, got {boxes:?}"
    );
    // Nested container converged across 2 passes -> blue, 45pt tall.
    assert!(
        boxes
            .iter()
            .any(|&(c, h)| c == Color::rgb(0x3b, 0x82, 0xf6) && (h - 45.0).abs() < 1.0),
        "expected nested container blue 45pt box, got {boxes:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn grid_template_areas_and_full_logical_properties_ltr_and_rtl() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>Grid Areas & Logical Properties</title>
          <style>
            @page { size: 500pt 400pt; margin: 20pt; }
            .shell {
              display: grid;
              grid-template-columns: 120pt 1fr;
              grid-template-rows: 40pt 80pt 30pt;
              grid-template-areas:
                "hdr hdr"
                "nav main"
                "ftr ftr";
              inline-size: 400pt;
            }
            .hdr  { grid-area: hdr;  background-color: #111111; }
            .nav  { grid-area: nav;  background-color: #222222; }
            .main { grid-area: main; background-color: #333333; }
            .ftr  { grid-area: ftr;  background-color: #444444; }
            .ltr-box {
              direction: ltr;
              inline-size: 200pt;
              block-size: 40pt;
              margin-inline: 10pt 20pt;
              padding-block: 4pt 8pt;
              border-inline-start: 3pt solid #ff0000;
              border-block-end-width: 2pt;
              border-block-end-style: solid;
              border-block-end-color: #0000ff;
              border-start-start-radius: 6pt;
              border-end-end-radius: 10pt;
              position: relative;
              inset-inline-start: 5pt;
            }
            .rtl-box {
              direction: rtl;
              margin-inline: 10pt 20pt;
              padding-inline: 4pt 12pt;
              border-inline-start: 3pt solid #00ff00;
              border-start-start-radius: 6pt;
              border-end-end-radius: 10pt;
              position: relative;
              inset-inline-start: 5pt;
            }
          </style>
        </head>
        <body>
          <div class="shell">
            <div class="ftr">Footer</div>
            <div class="main">Main</div>
            <div class="nav">Nav</div>
            <div class="hdr">Header</div>
          </div>
          <div id="ltr" class="ltr-box">LTR</div>
          <div id="rtl" class="rtl-box">RTL</div>
        </body>
        </html>
    "#;

    let doc = Document::parse_html(html).unwrap();
    let mut sheet = pagedom_css::Stylesheet::default();
    for css in doc.style_sheets() {
        pagedom_css::parser::parse_stylesheet_into(&css, &mut sheet);
    }
    let tree = pagedom_css::resolve_styles(&doc, &sheet, PageStyle::default());
    let by_id = |id: &str| {
        doc.descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| e.id() == Some(id)))
            .unwrap()
    };

    // Logical properties in LTR:
    let ltr = tree.get(by_id("ltr"));
    assert_eq!(ltr.margin.left, Pt(10.0));
    assert_eq!(ltr.margin.right, Pt(20.0));
    assert_eq!(ltr.padding.top, Pt(4.0));
    assert_eq!(ltr.padding.bottom, Pt(8.0));
    assert_eq!(ltr.borders.left.width, Pt(3.0));
    assert_eq!(ltr.borders.bottom.width, Pt(2.0));
    assert_eq!(ltr.border_radius.top_left, Pt(6.0));
    assert_eq!(ltr.border_radius.bottom_right, Pt(10.0));
    assert_eq!(ltr.left(), &pagedom_css::InsetValue::Length(Pt(5.0)));

    // Logical properties flipped in RTL:
    let rtl = tree.get(by_id("rtl"));
    assert_eq!(rtl.margin.right, Pt(10.0));
    assert_eq!(rtl.margin.left, Pt(20.0));
    assert_eq!(rtl.padding.right, Pt(4.0));
    assert_eq!(rtl.padding.left, Pt(12.0));
    assert_eq!(rtl.borders.right.width, Pt(3.0));
    assert_eq!(rtl.border_radius.top_right, Pt(6.0));
    assert_eq!(rtl.border_radius.bottom_left, Pt(10.0));
    assert_eq!(rtl.right(), &pagedom_css::InsetValue::Length(Pt(5.0)));

    // Verify grid-template-areas physical placement (even though DOM order is reversed!):
    let layout = layout_html(html);
    let find_box = |col: Color| {
        layout.pages[0]
            .fragments
            .iter()
            .find_map(|f| match &f.kind {
                FragmentKind::Box { background, .. } if *background == col => Some(f.rect),
                _ => None,
            })
            .expect("area box")
    };
    let hdr = find_box(Color::rgb(0x11, 0x11, 0x11));
    let nav = find_box(Color::rgb(0x22, 0x22, 0x22));
    let main = find_box(Color::rgb(0x33, 0x33, 0x33));
    let ftr = find_box(Color::rgb(0x44, 0x44, 0x44));

    // Header spans full 400pt width at top; footer spans full 400pt width at bottom.
    assert!((hdr.width.raw() - 400.0).abs() < 1.0);
    assert!((ftr.width.raw() - 400.0).abs() < 1.0);
    assert!(hdr.y.raw() < nav.y.raw());
    assert!((nav.y.raw() - main.y.raw()).abs() < 0.5);
    assert!((nav.width.raw() - 120.0).abs() < 1.0);
    assert!((main.width.raw() - 280.0).abs() < 1.0);
    assert!(main.x.raw() > nav.x.raw() + 119.0);
    assert!(ftr.y.raw() > nav.y.raw() + 79.0);

    // Non-rectangular `grid-template-areas` must be rejected per CSS Grid L1 §7.3.
    let bad_sheet = parse_stylesheet(r#".bad { grid-template-areas: "a b" "b a"; }"#);
    assert_eq!(bad_sheet.rules[0].declarations.len(), 0);
}

#[test]
fn inline_svg_inherits_css_color_vars_fill_stroke_and_loads_virtual_images() {
    let png = minimal_1x1_png();
    let loader = Arc::new(MemoryResourceLoader::new().with_resource("badge.png", png));

    let html = r##"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>Inline SVG CSS</title>
          <style>
            :root { --brand: #2563eb; --stroke-w: 3px; }
            .icon-wrap { color: var(--brand); font-size: 16pt; }
            .icon-wrap svg path.accent { fill: var(--brand); stroke: #1e3a8a; stroke-width: var(--stroke-w); fill-opacity: 0.85; }
          </style>
        </head>
        <body>
          <div class="icon-wrap">
            <svg width="80" height="40" viewBox="0 0 80 40" stroke="currentColor">
              <path class="accent" d="M2 2 H38 V38 H2 Z" fill="#cccccc"/>
              <image href="badge.png" x="44" y="4" width="32" height="32"/>
              <image href="https://blocked.example/remote.png" x="0" y="0" width="10" height="10"/>
            </svg>
          </div>
        </body>
        </html>
    "##;

    let doc = Document::parse_html(html).unwrap();
    let mut sheet = pagedom_css::Stylesheet::default();
    for css in doc.style_sheets() {
        pagedom_css::parser::parse_stylesheet_into(&css, &mut sheet);
    }
    let style_tree = pagedom_css::resolve_styles(&doc, &sheet, PageStyle::default());
    let mut font_cx = FontContext::new();
    let collector = pagedom_layout::diagnostics::DiagnosticCollector::new();
    let (layout, _) = pagedom_layout::layout_document_profiled_with_diagnostics(
        &doc,
        &style_tree,
        &mut font_cx,
        10,
        64,
        None,
        Some(loader.as_ref()),
        false,
        Some(&collector),
    )
    .expect("layout");

    // Inspect serialized inline SVG XML passed to the PDF backend.
    let svg_xml = layout.pages[0]
        .fragments
        .iter()
        .find_map(|f| match &f.kind {
            FragmentKind::Image {
                source: ImageSource::Svg(bytes),
                ..
            } => Some(String::from_utf8(bytes.as_ref().clone()).unwrap()),
            _ => None,
        })
        .expect("inline svg fragment");

    assert!(
        svg_xml.contains(r##"color="#2563eb""##),
        "expected inherited color for currentColor, got:\n{svg_xml}"
    );
    assert!(
        svg_xml.contains("fill:#2563eb;"),
        "expected stylesheet fill override, got:\n{svg_xml}"
    );
    assert!(
        svg_xml.contains("stroke:#1e3a8a;"),
        "expected stylesheet stroke override, got:\n{svg_xml}"
    );
    assert!(
        svg_xml.contains("fill-opacity:0.8500;"),
        "expected stylesheet fill-opacity, got:\n{svg_xml}"
    );
    assert!(
        svg_xml.contains("data:image/png;base64,"),
        "expected ResourceLoader <image> inlined as data URI, got:\n{svg_xml}"
    );
    assert!(
        !svg_xml.contains("https://blocked.example/remote.png"),
        "blocked remote URL must not leak into SVG XML:\n{svg_xml}"
    );

    let diags = collector.finish();
    assert!(
        diags
            .iter()
            .any(|d| d.code == DiagnosticCode::BlockedRemoteResource),
        "expected BlockedRemoteResource diagnostic, got {diags:?}"
    );

    // Full PDF emission succeeds and is deterministic.
    let opts = RenderOptions {
        resource_loader: Some(loader),
        ..RenderOptions::default()
    };
    let engine = Engine::new();
    let pdf1 = engine.render_html_with(html, &opts).expect("pdf 1");
    let pdf2 = engine.render_html_with(html, &opts).expect("pdf 2");
    assert_eq!(pdf1, pdf2);
}

#[test]
#[allow(clippy::too_many_lines)]
fn empty_cells_hide_line_clamp_and_background_origin() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>Visual & Table Polish</title>
          <style>
            @page { size: 420pt 500pt; margin: 20pt; }
            table.hide-empty { border-collapse: separate; border-spacing: 4pt; empty-cells: hide; }
            table.hide-empty td { border: 1pt solid #111111; background-color: #fde68a; padding: 4pt; width: 60pt; }
            .clamped {
              width: 120pt;
              font-size: 12pt;
              overflow: hidden;
              display: -webkit-box;
              -webkit-line-clamp: 2;
            }
            .origin-content {
              width: 140pt;
              height: 80pt;
              border: 10pt solid #000000;
              padding: 15pt;
              background-origin: content-box;
              background-clip: border-box;
              background-image: linear-gradient(90deg, #ff0000, #0000ff);
            }
          </style>
        </head>
        <body>
          <table class="hide-empty">
            <tr><td>Filled</td><td>   </td></tr>
          </table>
          <p class="clamped">
            This is a deliberately long paragraph that wraps across many visual lines so that line-clamp must truncate it cleanly at two lines with an ellipsis.
          </p>
          <div class="origin-content">Gradient</div>
        </body>
        </html>
    "#;

    let doc = Document::parse_html(html).unwrap();
    let mut sheet = pagedom_css::Stylesheet::default();
    for css in doc.style_sheets() {
        pagedom_css::parser::parse_stylesheet_into(&css, &mut sheet);
    }
    let style_tree = pagedom_css::resolve_styles(&doc, &sheet, PageStyle::default());

    // Verify cascaded values directly.
    let table_node = doc
        .descendants(doc.root())
        .find(|&n| doc.element(n).is_some_and(|e| e.tag == "table"))
        .unwrap();
    assert_eq!(style_tree.get(table_node).empty_cells, EmptyCells::Hide);

    let origin_node = doc
        .descendants(doc.root())
        .find(|&n| {
            doc.element(n)
                .is_some_and(|e| e.has_class("origin-content"))
        })
        .unwrap();
    assert_eq!(
        style_tree.get(origin_node).background_origin(),
        BackgroundOrigin::ContentBox
    );

    let layout = layout_html(html);

    // 1. `empty-cells: hide`: only 1 yellow cell box should be emitted (the empty whitespace cell is hidden).
    let yellow_cells = layout.pages[0]
        .fragments
        .iter()
        .filter(|f| {
            matches!(
                &f.kind,
                FragmentKind::Box { background, .. } if *background == Color::rgb(0xfd, 0xe6, 0x8a)
            )
        })
        .count();
    assert_eq!(yellow_cells, 1, "expected empty cell box to be hidden");

    // 2. `-webkit-line-clamp: 2`: paragraph produces exactly 2 text lines, ending with `…` or `...`.
    let clamped_lines: Vec<String> = layout.pages[0]
        .fragments
        .iter()
        .filter_map(|f| match &f.kind {
            FragmentKind::TextLine { runs, .. } => {
                let s: String = runs.iter().map(|r| r.text.as_str()).collect();
                (s.contains("This") || s.contains('\u{2026}') || s.contains("...")).then_some(s)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        clamped_lines.len(),
        2,
        "expected exactly 2 clamped lines, got {clamped_lines:?}"
    );
    assert!(
        clamped_lines[1].ends_with('\u{2026}') || clamped_lines[1].ends_with("..."),
        "expected trailing ellipsis on line 2, got {:?}",
        clamped_lines[1]
    );

    // 3. `background-origin: content-box`: linear gradient x1..x2 spans content box (inset by 10pt border + 15pt padding = 25pt),
    //    while `rect` spans full border box (width = 140 + 20 + 30 = 190pt).
    let painted = paint_document(&layout);
    let grad = painted[0]
        .commands
        .iter()
        .find_map(|cmd| match cmd {
            DrawCommand::FillLinearGradient { rect, x1, x2, .. } => Some((*rect, *x1, *x2)),
            _ => None,
        })
        .expect("linear gradient command");
    assert!((grad.0.width.raw() - 190.0).abs() < 1.0);
    assert!(
        ((grad.1.raw() - grad.0.x.raw()) - 25.0).abs() < 1.0,
        "expected x1 inset by 25pt (border+padding), got rect.x={}, x1={}",
        grad.0.x.raw(),
        grad.1.raw()
    );
    assert!(
        ((grad.2.raw() - grad.1.raw()) - 140.0).abs() < 1.0,
        "expected gradient span == content width 140pt, got {}",
        grad.2.raw() - grad.1.raw()
    );
}

#[test]
fn combined_v07_tailwind_template_pdf_ua1_and_pdf_a3a_ua1_deterministic() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <meta charset="utf-8"/>
          <title>v0.7.0 Modern Component Showcase</title>
          <style>
            :root { --primary: #1d4ed8; --muted: #64748b; }
            @page { size: A4; margin: 18mm; }
            .dashboard {
              display: grid;
              grid-template-columns: 160pt 1fr;
              grid-template-areas:
                "header header"
                "sidebar content";
              gap: 12pt;
            }
            .header  { grid-area: header; padding-block: 8pt; border-block-end: 2pt solid var(--primary); }
            .sidebar { grid-area: sidebar; container: pane / inline-size; }
            .content { grid-area: content; container: pane / inline-size; }
            .card {
              padding-inline: 10pt;
              padding-block: 8pt;
              border: 1pt solid #cbd5e1;
              border-start-start-radius: 6pt;
              border-end-end-radius: 6pt;
              color: var(--primary);
            }
            .card:has(> .summary) { background-color: #f8fafc; }
            @container pane (min-width: 240pt) {
              .card { background-color: #eff6ff; }
            }
            .summary {
              color: var(--muted);
              overflow: hidden;
              display: -webkit-box;
              -webkit-line-clamp: 2;
            }
            .card svg path { stroke: currentColor; stroke-width: 2px; fill: none; }
            table.metrics { border-collapse: separate; border-spacing: 3pt; empty-cells: hide; margin-block-start: 10pt; }
            table.metrics th, table.metrics td { border: 1pt solid #94a3b8; padding: 4pt 6pt; }
          </style>
        </head>
        <body>
          <div class="dashboard">
            <header class="header"><h1>Quarterly Component Report</h1></header>
            <aside class="sidebar">
              <div class="card">
                <svg width="20" height="20" viewBox="0 0 24 24" role="img" aria-label="Status icon">
                  <title>Status icon</title>
                  <path d="M5 12l5 5L20 7"/>
                </svg>
                <p class="summary">Compact sidebar summary text that clamps cleanly at two lines when constrained inside the narrow sidebar container.</p>
              </div>
            </aside>
            <main class="content">
              <div class="card">
                <p class="summary">Expanded main-column summary text that adapts via @container query and clamps cleanly at two lines if long enough to wrap further.</p>
                <table class="metrics">
                  <thead><tr><th scope="col">Metric</th><th scope="col">Value</th></tr></thead>
                  <tbody>
                    <tr><td>Revenue</td><td>$1.42M</td></tr>
                    <tr><td>Notes</td><td></td></tr>
                  </tbody>
                </table>
              </div>
            </main>
          </div>
        </body>
        </html>
    "#;

    let engine = Engine::new();
    for standard in [PdfStandard::PdfUa1, PdfStandard::PdfA3aUa1] {
        let opts = RenderOptions {
            pdf_standard: standard,
            creation_date: Some(PdfDateTime::EPOCH),
            ..RenderOptions::default()
        };
        let pdf1 = engine.render_html_with(html, &opts).expect("render 1");
        let pdf2 = engine.render_html_with(html, &opts).expect("render 2");
        assert!(pdf1.starts_with(b"%PDF-"));
        assert_eq!(
            pdf1, pdf2,
            "PDF output must be byte-for-byte deterministic for {standard:?}"
        );
    }
}
