//! End-to-end integration & determinism suite for `v0.8.0` features:
//! - Pillar 1: CSS `@property` (CSS Properties & Values Level 1)
//! - Pillar 2: CSS Color Level 5 (`from <color>` relative colors, `light-dark()`, `color-scheme`)
//! - Pillar 3: Individual transform properties (`translate`, `scale`, `rotate`)
//! - Pillar 4: Vector/PDF-native CSS `filter` subset
//! - Pillar 5: `place-*` shorthands, `text-wrap: balance` / `nowrap`, and `@supports`

use pagedom::{Engine, PdfDateTime, PdfStandard, RenderOptions};
use pagedom_css::{
    AlignContent, AlignItems, AlignSelf, Color, ColorMatrix, ColorScheme, JustifyContent,
    JustifyItems, JustifySelf, PageStyle, Pt, TextWrapMode, TextWrapStyle,
    compose_filter_color_matrix, compose_filter_opacity,
};
use pagedom_dom::Document;
use pagedom_layout::{ArtifactKind, FontContext, FragmentKind, FragmentTag, layout_document};
use pagedom_paint::{DrawCommand, paint_document};

fn resolve_html(html: &str) -> (Document, pagedom_css::StyleTree) {
    let doc = Document::parse_html(html).expect("html parse");
    let mut sheet = pagedom_css::Stylesheet::default();
    for css in doc.style_sheets() {
        pagedom_css::parser::parse_stylesheet_into(&css, &mut sheet);
    }
    let tree = pagedom_css::resolve_styles(&doc, &sheet, PageStyle::default());
    (doc, tree)
}

fn find_id(doc: &Document, id: &str) -> pagedom_dom::NodeId {
    doc.descendants(doc.root())
        .find(|&n| doc.element(n).is_some_and(|e| e.id() == Some(id)))
        .unwrap_or_else(|| panic!("missing element #{id}"))
}

fn layout_html(html: &str) -> pagedom_layout::LayoutDocument {
    let (doc, tree) = resolve_html(html);
    let mut font_cx = FontContext::new();
    layout_document(&doc, &tree, &mut font_cx, 100).expect("layout")
}

#[test]
fn pillar1_at_property_registration_non_inheritance_and_fallback() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>@property</title>
          <style>
            @property --tw-accent {
              syntax: "<color>";
              inherits: false;
              initial-value: #2563eb;
            }
            @property --tw-pad {
              syntax: "<length>";
              inherits: true;
              initial-value: 10pt;
            }
            /* Invalid: initial-value is not computationally independent (uses em). */
            @property --bad-em {
              syntax: "<length>";
              inherits: false;
              initial-value: 2em;
            }
            /* Invalid: initial-value uses var(). */
            @property --bad-var {
              syntax: "<color>";
              inherits: false;
              initial-value: var(--tw-accent);
            }
            /* Invalid: missing initial-value for non-universal syntax. */
            @property --bad-missing {
              syntax: "<length>";
              inherits: false;
            }
            .parent {
              --tw-accent: #dc2626;
              --tw-pad: 24pt;
              color: var(--tw-accent);
              padding-left: var(--tw-pad);
            }
            .child {
              color: var(--tw-accent);
              padding-left: var(--tw-pad);
            }
            .invalid-override {
              --tw-pad: not-a-length;
              padding-left: var(--tw-pad);
            }
            .kw-initial {
              --tw-pad: initial;
              padding-left: var(--tw-pad);
            }
            @layer base {
              @property --layered-prop {
                syntax: "<integer>";
                inherits: false;
                initial-value: 4;
              }
            }
          </style>
        </head>
        <body>
          <div id="parent" class="parent">
            <div id="child" class="child"></div>
            <div id="inv" class="invalid-override"></div>
            <div id="init" class="kw-initial"></div>
          </div>
        </body>
        </html>
    "#;

    let (doc, tree) = resolve_html(html);
    assert!(tree.properties().get("--tw-accent").is_some());
    assert!(tree.properties().get("--tw-pad").is_some());
    assert!(tree.properties().get("--layered-prop").is_some());
    assert!(tree.properties().get("--bad-em").is_none());
    assert!(tree.properties().get("--bad-var").is_none());
    assert!(tree.properties().get("--bad-missing").is_none());

    let parent = tree.get(find_id(&doc, "parent"));
    let child = tree.get(find_id(&doc, "child"));
    let inv = tree.get(find_id(&doc, "inv"));
    let init = tree.get(find_id(&doc, "init"));

    // Parent gets authored #dc2626; child resets to registered initial-value #2563eb (inherits: false).
    assert_eq!(parent.color, Color::rgb(0xdc, 0x26, 0x26));
    assert_eq!(child.color, Color::rgb(0x25, 0x63, 0xeb));

    // Inheriting property propagates to child, falls back to parent on invalid override,
    // and resets to initial-value on `initial`.
    assert_eq!(parent.padding.left, Pt(24.0));
    assert_eq!(child.padding.left, Pt(24.0));
    assert_eq!(inv.padding.left, Pt(24.0));
    assert_eq!(init.padding.left, Pt(10.0));
}

#[test]
fn pillar2_color_scheme_light_dark_and_relative_colors() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>CSS Color Level 5</title>
          <style>
            .light {
              color-scheme: light;
              color: light-dark(#111111, #eeeeee);
              background-color: rgb(from #1e40af r g b / 50%);
            }
            .dark {
              color-scheme: dark;
              color: light-dark(#111111, #eeeeee);
              background-color: hsl(from #ff0000 calc(h + 120) s l);
            }
            .from-cc-parent {
              color: #ff0000;
            }
            .from-cc-child {
              color: rgb(from currentColor r g b / 50%);
              background-color: oklch(from #2563eb calc(l + 0.1) c h / 0.8);
              border-left: 2pt solid lab(from #16a34a l a b);
              border-right: 2pt solid lch(from #f59e0b l c h);
              border-top: 2pt solid hwb(from #0ea5e9 h w b);
              border-bottom: 2pt solid oklab(from #9333ea l a b);
            }
          </style>
        </head>
        <body>
          <div id="light" class="light"></div>
          <div id="dark" class="dark"></div>
          <div class="from-cc-parent">
            <div id="cc" class="from-cc-child"></div>
          </div>
        </body>
        </html>
    "#;

    let (doc, tree) = resolve_html(html);
    let light = tree.get(find_id(&doc, "light"));
    let dark = tree.get(find_id(&doc, "dark"));
    let cc = tree.get(find_id(&doc, "cc"));

    assert_eq!(light.color_scheme, ColorScheme::Light);
    assert_eq!(light.color, Color::rgb(0x11, 0x11, 0x11));
    assert_eq!(light.background_color, Color::rgba(0x1e, 0x40, 0xaf, 128));

    assert_eq!(dark.color_scheme, ColorScheme::Dark);
    assert_eq!(dark.color, Color::rgb(0xee, 0xee, 0xee));
    // Red (h=0) + 120deg -> Green
    assert!(dark.background_color.g > 240 && dark.background_color.r < 10);

    // `color: rgb(from currentColor ...)` resolves against inherited parent color (#ff0000).
    assert_eq!(cc.color, Color::rgba(255, 0, 0, 128));
    assert_eq!(cc.background_color.a, 204);
    assert!(cc.background_color.b > cc.background_color.r);
    assert!(cc.borders.left.color.g > 120);
    assert!(cc.borders.right.color.r > 200);
    assert!(cc.borders.top.color.b > 180);
    assert!(cc.borders.bottom.color.b > 150);
}

#[test]
fn pillar3_individual_transforms_composition_order() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>Individual Transforms</title>
          <style>
            .box {
              width: 100pt;
              height: 50pt;
              transform-origin: 0 0;
              translate: 10pt 20pt;
              rotate: 90deg;
              scale: 2 3;
              transform: translate(5pt, 0pt);
            }
          </style>
        </head>
        <body>
          <div id="box" class="box"></div>
        </body>
        </html>
    "#;

    let (doc, tree) = resolve_html(html);
    let style = tree.get(find_id(&doc, "box"));
    assert!(style.has_transform());

    let mat = style.effective_transform_matrix(0.0, 0.0, 100.0, 50.0);
    // Order: translate(10, 20) * rotate(90deg) * scale(2, 3) * translate(5, 0)
    // Apply to origin (0, 0):
    //   translate(5, 0) -> (5, 0)
    //   scale(2, 3) -> (10, 0)
    //   rotate(90deg) -> (0, 10)
    //   translate(10, 20) -> (10, 30)
    assert!((mat[4] - 10.0).abs() < 1e-3, "tx = {}", mat[4]);
    assert!((mat[5] - 30.0).abs() < 1e-3, "ty = {}", mat[5]);

    let layout = layout_html(html);
    let has_push_transform = layout.pages[0]
        .fragments
        .iter()
        .any(|f| matches!(f.kind, FragmentKind::PushTransform(_)));
    assert!(has_push_transform, "expected PushTransform fragment");
}

#[test]
fn pillar4_filter_color_matrix_and_artifact_drop_shadow() {
    // Unit-check W3C matrix math
    let gs = ColorMatrix::grayscale(1.0).apply(Color::rgb(255, 0, 0));
    assert_eq!(gs.r, gs.g);
    assert_eq!(gs.g, gs.b);
    assert_eq!(gs.r, 54); // 0.2126 * 255 = 54.21

    let inv = ColorMatrix::invert(1.0).apply(Color::rgb(10, 20, 30));
    assert_eq!(inv, Color::rgb(245, 235, 225));

    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>CSS Filters</title>
          <style>
            .filtered {
              width: 120pt;
              height: 40pt;
              background-color: #ff0000;
              color: #00ff00;
              opacity: 0.8;
              filter: grayscale(100%) opacity(50%) drop-shadow(3pt 4pt 2pt #000000);
            }
          </style>
        </head>
        <body>
          <div id="f" class="filtered">Hello Filter</div>
        </body>
        </html>
    "#;

    let (doc, tree) = resolve_html(html);
    let style = tree.get(find_id(&doc, "f"));
    assert_eq!(style.filters().len(), 3);
    assert!(compose_filter_color_matrix(style.filters()).is_some());
    assert!((compose_filter_opacity(style.filters()) - 0.5).abs() < 1e-4);

    let layout = layout_html(html);
    let dl = paint_document(&layout);

    // Filtered background #ff0000 should be grayscale (54, 54, 54) in the display list.
    let has_grayscale_fill = dl[0].commands.iter().any(|c| match c {
        DrawCommand::FillRect { color, .. } => {
            color.a == 255 && color.r == 54 && color.g == 54 && color.b == 54
        }
        _ => false,
    });
    assert!(
        has_grayscale_fill,
        "expected grayscale(100%) #ff0000 fill (54,54,54) in display list"
    );

    // Combined opacity should be 0.8 * 0.5 = 0.4.
    let pushed_opacity = dl[0].commands.iter().find_map(|c| match c {
        DrawCommand::PushOpacity(o) => Some(*o),
        _ => None,
    });
    assert!(
        pushed_opacity.is_some_and(|o| (o - 0.4).abs() < 1e-4),
        "expected composed opacity 0.4, got {pushed_opacity:?}"
    );

    // Drop shadow box fragments must be artifact-tagged for PDF/UA-1.
    let has_artifact_shadow = layout.pages[0].fragments.iter().any(|f| {
        matches!(
            &f.kind,
            FragmentKind::Box { box_shadows, .. } if !box_shadows.is_empty()
        ) && f.tag == FragmentTag::Artifact(ArtifactKind::Layout)
    });
    assert!(has_artifact_shadow, "expected artifact-tagged drop-shadow");
}

#[test]
fn pillar5_place_shorthands_text_wrap_balance_and_supports() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>Pillar 5</title>
          <style>
            @supports (color-scheme: dark) and (translate: 10px) and (scale: 1.5) and (rotate: 15deg) and (filter: grayscale(50%)) and (place-items: center) and (text-wrap: balance) {
              .ok { color: #16a34a; }
            }
            .grid {
              display: grid;
              place-items: center start;
              place-content: space-between center;
            }
            .item {
              place-self: end center;
            }
            .nw { text-wrap: nowrap; }
            .bal {
              width: 180pt;
              font-size: 16pt;
              text-wrap: balance;
            }
            .wrap {
              width: 180pt;
              font-size: 16pt;
              text-wrap: wrap;
            }
          </style>
        </head>
        <body>
          <div id="ok" class="ok">Supported</div>
          <div id="grid" class="grid"><div id="item" class="item">Cell</div></div>
          <p id="nw" class="nw">No wrapping here</p>
          <h2 id="bal" class="bal">Balanced editorial headline with trailing word</h2>
          <h2 id="wrap" class="wrap">Balanced editorial headline with trailing word</h2>
        </body>
        </html>
    "#;

    let (doc, tree) = resolve_html(html);
    assert_eq!(
        tree.get(find_id(&doc, "ok")).color,
        Color::rgb(0x16, 0xa3, 0x4a)
    );
    let grid = tree.get(find_id(&doc, "grid"));
    assert_eq!(grid.align_items(), AlignItems::Center);
    assert_eq!(grid.justify_items(), JustifyItems::Start);
    assert_eq!(grid.align_content(), AlignContent::SpaceBetween);
    assert_eq!(grid.justify_content(), JustifyContent::Center);

    let item = tree.get(find_id(&doc, "item"));
    assert_eq!(item.align_self(), AlignSelf::FlexEnd);
    assert_eq!(item.justify_self(), JustifySelf::Center);

    assert_eq!(
        tree.get(find_id(&doc, "nw")).text_wrap_mode,
        TextWrapMode::NoWrap
    );
    assert_eq!(
        tree.get(find_id(&doc, "bal")).text_wrap_style,
        TextWrapStyle::Balance
    );

    // Verify balanced headline has tighter line-width spread than default wrap.
    let spread = |cls: &str| {
        let doc_html = format!(
            r"<!DOCTYPE html><html><head><style>
                @page {{ size: 300pt 200pt; margin: 10pt; }}
                h2 {{ width: 190pt; font-size: 14pt; text-wrap: {cls}; }}
            </style></head><body><h2>Quarterly Design System Performance Report</h2></body></html>"
        );
        let l = layout_html(&doc_html);
        let widths: Vec<f32> = l.pages[0]
            .fragments
            .iter()
            .filter_map(|f| match &f.kind {
                FragmentKind::TextLine { runs, .. } => Some(
                    runs.iter()
                        .map(|r| {
                            r.x_offset.raw() + r.glyphs.iter().map(|g| g.x_advance).sum::<f32>()
                        })
                        .fold(0.0_f32, f32::max),
                ),
                _ => None,
            })
            .collect();
        let min_w = widths.iter().copied().fold(f32::INFINITY, f32::min);
        let max_w = widths.iter().copied().fold(0.0_f32, f32::max);
        (widths.len(), max_w - min_w)
    };
    let (bal_n, bal_spread) = spread("balance");
    let (wrap_n, wrap_spread) = spread("wrap");
    assert_eq!(bal_n, wrap_n, "balance must preserve natural line count");
    assert!(
        bal_spread <= wrap_spread + 0.5,
        "balance spread ({bal_spread}) should be <= wrap spread ({wrap_spread})"
    );
}

#[test]
fn tailwind_v4_showcase_conformance_and_determinism() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head>
          <title>Pagedom v0.8 Showcase</title>
          <style>
            @layer theme, base, components;
            @property --tw-ring-color {
              syntax: "<color>";
              inherits: false;
              initial-value: #3b82f6;
            }
            @layer components {
              .card {
                display: grid;
                place-items: center;
                padding: 16pt;
                border-radius: 6pt;
                background-color: oklch(from #1e40af calc(l + 0.25) c h / 0.15);
                border: 1pt solid var(--tw-ring-color);
                translate: 4pt 2pt;
                rotate: 1deg;
                scale: 1.02;
                filter: grayscale(20%) drop-shadow(2pt 2pt 3pt #000000);
              }
              .title {
                text-wrap: balance;
                font-size: 16pt;
                font-weight: 700;
                color: light-dark(#0f172a, #f8fafc);
              }
            }
          </style>
        </head>
        <body>
          <div class="card">
            <h1 class="title">Modern Design System Tokens in Pure Rust PDF</h1>
            <p>Rendered deterministically with zero C dependencies.</p>
          </div>
        </body>
        </html>
    "#;

    for standard in [
        PdfStandard::Standard,
        PdfStandard::PdfUa1,
        PdfStandard::PdfA3aUa1,
    ] {
        let opts = RenderOptions {
            pdf_standard: standard,
            creation_date: Some(PdfDateTime::EPOCH),
            ..RenderOptions::default()
        };
        let pdf1 = Engine::new()
            .render_html_with(html, &opts)
            .expect("first render");
        let pdf2 = Engine::new()
            .render_html_with(html, &opts)
            .expect("second render");
        assert!(pdf1.starts_with(b"%PDF-"));
        assert_eq!(
            pdf1, pdf2,
            "PDF output must be byte-for-byte deterministic for {standard:?}"
        );
    }
}

#[test]
fn review_fix_1_text_wrap_nowrap_on_normal_text() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head><style>
            @page { size: 140pt 200pt; margin: 10pt; }
            p { font-size: 12pt; width: 100pt; text-wrap: nowrap; }
        </style></head>
        <body><p>This is a very long paragraph that must stay on a single line without wrapping at all.</p></body>
        </html>
    "#;
    let layout = layout_html(html);
    let line_count = layout.pages[0]
        .fragments
        .iter()
        .filter(|f| matches!(f.kind, FragmentKind::TextLine { .. }))
        .count();
    assert_eq!(
        line_count, 1,
        "text-wrap: nowrap must keep normal text on 1 line"
    );
}

#[test]
fn review_fix_2_filter_on_transparent_box_and_inline_svg() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head><style>
            @page { size: 300pt 200pt; margin: 10pt; }
            .ghost { width: 80pt; height: 30pt; filter: drop-shadow(2pt 3pt 1pt #000000); }
            .icon {
              width: 40pt; height: 40pt;
              opacity: 0.5;
              filter: opacity(50%) grayscale(100%) drop-shadow(2pt 2pt 1pt #000000);
            }
            .flex { display: flex; }
            .flex-item {
              width: 50pt; height: 20pt;
              opacity: 0.5;
              filter: drop-shadow(1pt 1pt 0 #000000);
            }
        </style></head>
        <body>
          <div class="ghost"></div>
          <svg class="icon" viewBox="0 0 10 10"><rect width="10" height="10" fill="red"/></svg>
          <div class="flex"><div class="flex-item"></div></div>
        </body>
        </html>
    "#;
    let layout = layout_html(html);
    let dl = paint_document(&layout);

    let shadow_count = layout.pages[0]
        .fragments
        .iter()
        .filter(|f| {
            matches!(
                &f.kind,
                FragmentKind::Box { box_shadows, .. } if !box_shadows.is_empty()
            ) && f.tag == FragmentTag::Artifact(ArtifactKind::Layout)
        })
        .count();
    assert!(
        shadow_count >= 3,
        "expected artifact-tagged shadows for transparent div, svg, and flex item; got {shadow_count}"
    );

    // SVG effective opacity should be 0.5 * 0.5 = 0.25.
    let has_quarter_opacity = dl[0]
        .commands
        .iter()
        .any(|c| matches!(c, DrawCommand::PushOpacity(o) if (*o - 0.25).abs() < 1e-4));
    assert!(
        has_quarter_opacity,
        "expected composed opacity 0.25 on filtered SVG"
    );
}

#[test]
fn review_fix_3_text_wrap_balance_center_and_justify() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head><style>
            @page { size: 300pt 200pt; margin: 10pt; }
            .centered { width: 190pt; font-size: 14pt; text-wrap: balance; text-align: center; }
            .justified { width: 190pt; font-size: 14pt; text-wrap: balance; text-align: justify; }
        </style></head>
        <body>
          <h2 class="centered">Quarterly Design System Performance Report</h2>
          <p class="justified">Quarterly Design System Performance Report with extra words for justification testing.</p>
        </body>
        </html>
    "#;
    let layout = layout_html(html);
    let lines: Vec<_> = layout.pages[0]
        .fragments
        .iter()
        .filter_map(|f| match &f.kind {
            FragmentKind::TextLine { runs, .. } => Some(runs.as_slice()),
            _ => None,
        })
        .collect();
    assert!(lines.len() >= 2, "expected multiple lines");
    // Centered first line should have positive x_offset.
    assert!(
        lines[0].first().is_some_and(|r| r.x_offset.raw() > 0.0),
        "expected centered balanced line to be shifted right"
    );
}

#[test]
fn review_fix_4_at_property_in_page_margin_box() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head><style>
            @property --hdr-color {
              syntax: "<color>";
              inherits: false;
              initial-value: #2563eb;
            }
            body { --hdr-color: #dc2626; }
            @page {
              @top-left {
                content: "Header";
                color: var(--hdr-color);
              }
            }
        </style></head>
        <body><p>Body</p></body>
        </html>
    "#;
    let (_doc, tree) = resolve_html(html);
    let page = tree.resolve_page(1, None, false);
    let mb = page
        .margin_boxes
        .iter()
        .find(|m| m.kind == pagedom_css::MarginBoxKind::TopLeft)
        .expect("top-left margin box");
    assert_eq!(mb.style.color, Color::rgb(0x25, 0x63, 0xeb));
}

#[test]
fn review_fix_5_at_property_same_element_deps_and_cycles() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head><style>
            @property --a { syntax: "<length>"; inherits: false; initial-value: 5pt; }
            @property --b { syntax: "<length>"; inherits: false; initial-value: 1pt; }
            @property --x { syntax: "<length>"; inherits: false; initial-value: 7pt; }
            @property --y { syntax: "<length>"; inherits: false; initial-value: 9pt; }
            .dep {
              --b: var(--a);
              --a: 20pt;
              padding-left: var(--b);
            }
            .cycle {
              --x: var(--y);
              --y: var(--x);
              padding-left: var(--x);
              padding-right: var(--y);
            }
            .invalid-dep {
              --a: not-a-length;
              --b: var(--a);
              padding-left: var(--b);
            }
            .initial-dep {
              --a: initial;
              --b: var(--a);
              padding-left: var(--b);
            }
        </style></head>
        <body>
          <div id="dep" class="dep"></div>
          <div id="cycle" class="cycle"></div>
          <div id="invalid-dep" class="invalid-dep"></div>
          <div id="initial-dep" class="initial-dep"></div>
        </body>
        </html>
    "#;
    let (doc, tree) = resolve_html(html);
    assert_eq!(tree.get(find_id(&doc, "dep")).padding.left, Pt(20.0));
    assert_eq!(tree.get(find_id(&doc, "cycle")).padding.left, Pt(7.0));
    assert_eq!(tree.get(find_id(&doc, "cycle")).padding.right, Pt(9.0));
    assert_eq!(tree.get(find_id(&doc, "invalid-dep")).padding.left, Pt(5.0));
    assert_eq!(tree.get(find_id(&doc, "initial-dep")).padding.left, Pt(5.0));
}

#[test]
fn review_fix_6_length_syntax_rejects_percent_calc() {
    let length_syn = pagedom_css::PropertySyntax::parse("<length>").unwrap();
    let lp_syn = pagedom_css::PropertySyntax::parse("<length-percentage>").unwrap();
    assert!(length_syn.matches_value("calc(10px + 20pt)"));
    assert!(!length_syn.matches_value("calc(50% + 10px)"));
    assert!(lp_syn.matches_value("calc(50% + 10px)"));
}

#[test]
fn review_fix_7_place_baseline_color_scheme_only_and_deferred_colors() {
    let html = r#"
        <!DOCTYPE html>
        <html lang="en">
        <head><style>
            .p1 { place-items: baseline; }
            .p2 { place-self: baseline; }
            .bad-only-1 { color-scheme: dark; }
            .bad-only-1 { color-scheme: only only light; }
            .bad-only-2 { color-scheme: dark; }
            .bad-only-2 { color-scheme: light only dark; }
            .deferred {
              color-scheme: dark;
              color: #0000ff;
              background-color: rgb(from light-dark(#111111, #eeeeee) r g b / 50%);
              border-left: 2pt solid color-mix(in oklch, currentColor 50%, white);
            }
        </style></head>
        <body>
          <div id="p1" class="p1"></div>
          <div id="p2" class="p2"></div>
          <div id="b1" class="bad-only-1"></div>
          <div id="b2" class="bad-only-2"></div>
          <div id="def" class="deferred"></div>
        </body>
        </html>
    "#;
    let (doc, tree) = resolve_html(html);
    assert_eq!(
        tree.get(find_id(&doc, "p1")).align_items(),
        AlignItems::Baseline
    );
    assert_eq!(
        tree.get(find_id(&doc, "p2")).align_self(),
        AlignSelf::Baseline
    );
    assert_eq!(
        tree.get(find_id(&doc, "b1")).color_scheme,
        ColorScheme::Dark
    );
    assert_eq!(
        tree.get(find_id(&doc, "b2")).color_scheme,
        ColorScheme::Dark
    );
    let def = tree.get(find_id(&doc, "def"));
    assert_eq!(def.background_color, Color::rgba(0xee, 0xee, 0xee, 128));
    assert!(def.borders.left.color.b > 200 && def.borders.left.color.r > 80);
}
