//! End-to-end crash, hang, `DoS`, finiteness, and `x86_64`/`wasm32` determinism
//! regression suite (`docs/refactor-plan.md` Step 2).

use std::fmt::Write as _;

use pagedom::{Engine, RenderOptions};
use pagedom_css::{CmykColor, Color, ColorMatrix, PageStyle, Pt, parse_stylesheet, resolve_styles};
use pagedom_dom::Document;
use pagedom_layout::FragmentKind;

#[test]
fn non_ascii_svg_with_font_aliases_renders_without_panic() {
    let engine = Engine::new();
    // Test inline SVG containing multi-byte UTF-8, `<svg width="200">`, and aliases.
    let html = r##"<!DOCTYPE html><html><head><style>
        body { font-family: sans-serif; }
    </style></head><body>
        <svg width="200" height="80" viewBox="0 0 200 80">
            <style>.lbl { font-family: "MyAlias", sans-serif; } /* 日本語🚀 */</style>
            <rect width="200" height="80" fill="#eef"/>
            <text x="10" y="45" class="lbl">Héllo 日本語 🚀</text>
        </svg>
    </body></html>"##;

    let layout = engine
        .layout_html_with(html, &RenderOptions::default())
        .expect("layout non-ascii svg");
    // Verify `<svg width="200">` was NOT truncated to `"idth"` (200px = 150pt).
    let svg_img = layout.pages[0]
        .fragments
        .iter()
        .find(|f| matches!(f.kind, FragmentKind::Image { .. }))
        .expect("expected SVG image fragment");
    assert!(
        (svg_img.rect.width.raw() - Pt::from_px(200.0).raw()).abs() < 0.5,
        "expected width ~150pt (200px), got {:?}",
        svg_img.rect.width
    );
    assert!(
        (svg_img.rect.height.raw() - Pt::from_px(80.0).raw()).abs() < 0.5,
        "expected height ~60pt (80px), got {:?}",
        svg_img.rect.height
    );

    let pdf = engine.render_html(html).expect("render non-ascii svg");
    assert!(pdf.starts_with(b"%PDF-"));
}

#[test]
fn counter_style_huge_pad_is_capped_without_oom() {
    let html = r#"<!DOCTYPE html><html><head><style>
        @counter-style huge {
            system: numeric;
            symbols: "0" "1" "2" "3" "4" "5" "6" "7" "8" "9";
            pad: 2147483647 "0";
        }
        ol { list-style-type: huge; }
    </style></head><body>
        <ol><li>First item</li><li>Second item</li></ol>
    </body></html>"#;

    let engine = Engine::new();
    let pdf = engine.render_html(html).expect("render huge counter pad");
    assert!(pdf.starts_with(b"%PDF-"));
}

#[test]
fn deep_css_nesting_exponential_expansion_is_capped_fast() {
    // 28-deep `& &` nesting would expand to 2^28 = 268M copies without a byte cap.
    let mut css = String::from(".a {");
    for _ in 0..28 {
        css.push_str("& & {");
    }
    css.push_str("color: red;");
    for _ in 0..29 {
        css.push('}');
    }

    let sheet = parse_stylesheet(&css);
    // Must complete almost instantaneously and drop rules exceeding the 16 KiB cap.
    assert!(sheet.rules.len() <= 28);
}

#[test]
fn deep_color_mix_and_channel_unary_are_bounded_without_stack_overflow() {
    // 100-deep nested `color-mix()`
    let mut color_mix = String::new();
    for _ in 0..100 {
        color_mix.push_str("color-mix(in srgb, ");
    }
    color_mix.push_str("red");
    for _ in 0..100 {
        color_mix.push_str(", blue)");
    }

    // 200 unary `+` signs inside relative color `calc()`
    let pluses = "+ ".repeat(200);
    let css = format!(
        ".a {{ color: {color_mix}; background-color: rgb(from red calc({pluses} r) g b); }}"
    );
    let html = format!(
        r#"<!DOCTYPE html><html><head><style>{css}</style></head><body><p class="a">Hi</p></body></html>"#
    );

    let engine = Engine::new();
    let pdf = engine.render_html(&html).expect("render deep color-mix");
    assert!(pdf.starts_with(b"%PDF-"));
}

#[test]
fn twenty_combinator_selector_and_excessive_combinators_complete_fast() {
    // 40-deep nested `<div>` tree with a 20-combinator descendant selector that fails at the top.
    let mut html = String::from("<!DOCTYPE html><html><body>");
    for _ in 0..40 {
        html.push_str("<div>");
    }
    html.push_str("<p>Leaf</p>");
    for _ in 0..40 {
        html.push_str("</div>");
    }
    html.push_str("</body></html>");

    // 20 combinators: `.nonexistent div div ... p` (would backtrack C(40, 20) ~ 1.38e11 without memoization).
    let mut sel20 = String::from(".nonexistent");
    for _ in 0..19 {
        sel20.push_str(" div");
    }
    sel20.push_str(" p { color: red; }");

    // 65 combinators: exceeds `MAX_COMBINATORS = 64` and is rejected at parse time.
    let mut sel65 = String::from("div");
    for _ in 0..65 {
        sel65.push_str(" div");
    }
    sel65.push_str(" { color: blue; }");

    let doc = Document::parse_html(&html).expect("parse 40-deep dom");
    let sheet = parse_stylesheet(&format!("{sel20}\n{sel65}"));
    // `sel20` parses (20 <= 64); `sel65` is rejected (> 64).
    assert_eq!(sheet.rules.len(), 1);
    let _tree = resolve_styles(&doc, &sheet, PageStyle::default());
}

#[test]
fn extreme_background_position_and_wavy_underline_never_hang() {
    // 1x1 PNG data URI
    const TINY_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let html = format!(
        r#"<!DOCTYPE html><html><head><style>
        .bg-pos-huge {{
            width: 200pt;
            height: 80pt;
            background-image: url("{TINY_PNG}");
            background-repeat: repeat;
            background-position: 1e8pt -1e8pt;
        }}
        .wavy {{
            text-decoration: underline wavy #cc0000;
            transform: scale(0);
        }}
        </style></head><body>
            <div class="bg-pos-huge">Tiled</div>
            <p class="wavy">Collapsed wavy text</p>
        </body></html>"#
    );

    let engine = Engine::new();
    let pdf1 = engine.render_html(&html).expect("render extreme bg pos 1");
    let pdf2 = engine.render_html(&html).expect("render extreme bg pos 2");
    assert!(pdf1.starts_with(b"%PDF-"));
    assert_eq!(pdf1, pdf2);
}

#[test]
fn non_finite_html_td_width_and_css_values_render_safely() {
    // Verify `CmykColor::with_alpha` and `ColorMatrix` sanitize non-finite inputs.
    let cmyk = CmykColor::with_alpha(f32::NAN, f32::INFINITY, -5.0, 2.0, f32::NEG_INFINITY);
    assert_eq!(cmyk.c, 0.0);
    assert_eq!(cmyk.m, 1.0);
    assert_eq!(cmyk.y, 0.0);
    assert_eq!(cmyk.k, 1.0);
    assert_eq!(cmyk.a, 0.0);

    let mat = ColorMatrix::brightness(f32::NAN)
        .multiply(ColorMatrix::hue_rotate(f32::INFINITY))
        .multiply(ColorMatrix::contrast(f32::NEG_INFINITY));
    let out_col = mat.apply(Color::rgb(120, 80, 40));
    assert_eq!(out_col, Color::rgb(120, 80, 40));

    // HTML `<td width="inf">` and `<svg viewBox="0 0 inf inf">` + huge CSS dimensions.
    let html = r#"<!DOCTYPE html><html><head><style>
        .bad {
            width: 1e39pt;
            aspect-ratio: 1e38 / 1e-38;
            transform: rotate(1e39turn);
        }
    </style></head><body>
        <table>
            <tr><td width="inf">Inf width cell</td><td width="NaN">NaN cell</td><td width="100">Normal</td></tr>
        </table>
        <div class="bad">Safe box</div>
        <svg viewBox="0 0 inf inf"><rect width="10" height="10"/></svg>
    </body></html>"#;

    let engine = Engine::new();
    let pdf = engine
        .render_html(html)
        .expect("render non-finite html/css");
    assert!(pdf.starts_with(b"%PDF-"));
}

#[test]
fn container_query_inside_64_cell_table_matches_and_is_deterministic() {
    // 18 rows * 4 columns = 72 cells (>= PARALLEL_CELLS_THRESHOLD = 64), exercising
    // Rayon worker table-cell layout on `parallel` builds and sequential layout otherwise.
    let mut rows = String::new();
    for r in 0..18 {
        rows.push_str("<tr>");
        for c in 0..4 {
            let idx = r * 4 + c;
            let _ = write!(
                rows,
                r#"<td><div class="card"><span class="badge">Cell {idx}</span></div></td>"#
            );
        }
        rows.push_str("</tr>");
    }

    let html = format!(
        r"<!DOCTYPE html><html><head><style>
        @page {{ size: A4; margin: 36pt; }}
        table {{ width: 100%; table-layout: fixed; border-collapse: collapse; }}
        td {{ border: 0.5pt solid #ccc; padding: 4pt; }}
        .card {{ container-type: inline-size; }}
        .badge {{ color: #aa0000; font-size: 9pt; }}
        @container (min-width: 80pt) {{
            .badge {{ color: #123456; font-size: 14pt; }}
        }}
        </style></head><body>
        <table><tbody>{rows}</tbody></table>
        </body></html>"
    );

    let engine = Engine::new();
    let layout = engine
        .layout_html_with(&html, &RenderOptions::default())
        .expect("layout 72-cell container table");

    // Verify that EVERY single cell's `.badge` matched `@container (min-width: 80pt)`
    // (color = #123456, font-size = 14pt) — proving parallel table workers did NOT drop
    // container measurements!
    let mut matched_badges = 0_usize;
    let mut unmatched_badges = 0_usize;
    for page in &layout.pages {
        for frag in &page.fragments {
            if let FragmentKind::TextLine { runs, .. } = &frag.kind {
                for run in runs {
                    if run.text.contains("Cell") {
                        if run.color == Color::rgb(0x12, 0x34, 0x56)
                            && (run.font_size.raw() - 14.0).abs() < 0.05
                        {
                            matched_badges += 1;
                        } else {
                            unmatched_badges += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(
        unmatched_badges, 0,
        "every cell badge must receive @container styles even in parallel table workers"
    );
    assert_eq!(matched_badges, 72, "expected all 72 cell badges to match");

    let pdf1 = engine.render_html(&html).expect("render 1");
    let pdf2 = engine.render_html(&html).expect("render 2");
    assert_eq!(pdf1, pdf2);
}
