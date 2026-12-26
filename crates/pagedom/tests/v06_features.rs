//! End-to-end integration & determinism suite for `v0.6.0` features:
//! - Pillar 1: Per-document PDF image & SVG deduplication cache + `@font-face` /
//!   `register_font_with_family` SVG family aliases.
//! - Pillar 2: `display: contents`, shrink-to-fit `inline-flex`/`inline-grid`, and
//!   Flex/Grid fragmentation hardening (`break-before`, `break-after`, `break-inside: avoid`).
//! - Pillar 3: CSS Counter Styles Level 3 (`@counter-style` + predefined international styles).
//! - Pillar 4: Print typography polish (`text-align-last`, `text-underline-offset`, `tab-size`).

use std::fmt::Write as _;
use std::sync::Arc;

use pagedom::{Engine, MemoryResourceLoader, PdfDateTime, PdfStandard, RenderOptions};
use pagedom_css::{
    Display, ListStyleType, TabSize, TextAlignLast, TextUnderlineOffset, parse_stylesheet,
};
use pagedom_layout::FragmentKind;

fn minimal_1x1_png() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0xFC,
        0xCF, 0xC0, 0x50, 0x0F, 0x00, 0x04, 0x85, 0x01, 0x80, 0x84, 0xA9, 0x8C, 0x21, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

fn synthetic_large_png(width: u32, height: u32) -> Vec<u8> {
    // Build a valid uncompressed RGBA PNG with varied pixel rows so it is several KiB.
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    fn push_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(data);
        let mut crc_buf = Vec::with_capacity(4 + data.len());
        crc_buf.extend_from_slice(&kind);
        crc_buf.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
    }
    let mut raw = Vec::new();
    for y in 0..height {
        raw.push(0); // filter byte = None
        for x in 0..width {
            let v = ((x.wrapping_mul(37) ^ y.wrapping_mul(91)) & 0xFF) as u8;
            raw.extend_from_slice(&[v, v.wrapping_add(50), v.wrapping_add(120), 255]);
        }
    }
    // Wrap raw bytes in a valid zlib stored-blocks stream (BTYPE=00).
    let mut z = vec![0x78, 0x01]; // CMF/FLG
    let chunks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (idx, ch) in chunks.iter().enumerate() {
        let is_final = u8::from(idx + 1 == chunks.len());
        z.push(is_final);
        let len = ch.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(ch);
    }
    // Adler-32 checksum.
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &b in &raw {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    z.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());

    let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut png, *b"IHDR", &ihdr);
    push_chunk(&mut png, *b"IDAT", &z);
    push_chunk(&mut png, *b"IEND", &[]);
    png
}

#[test]
fn repeated_png_is_deduplicated_and_deterministic() {
    let logo = synthetic_large_png(64, 64);
    let logo_len = logo.len();
    assert!(
        logo_len > 8_000,
        "fixture PNG should be >8KiB, got {logo_len}"
    );

    let make_html = |pages: usize| {
        let mut body = String::new();
        for i in 0..pages {
            let _ = write!(
                body,
                "<section style='page-break-after: always;'><img src='logo.png' width='64' height='64' alt='Logo'><p>Page {}</p></section>",
                i + 1
            );
        }
        format!(
            "<!doctype html><html lang='en'><head><title>Dedup</title><style>@page {{ size: 220pt 180pt; margin: 20pt; }}</style></head><body>{body}</body></html>"
        )
    };

    let loader = Arc::new(MemoryResourceLoader::new().with_resource("logo.png", logo));
    let opts = RenderOptions {
        resource_loader: Some(loader),
        ..RenderOptions::default()
    };
    let engine = Engine::new();

    let pdf_1 = engine
        .render_html_with(&make_html(1), &opts)
        .expect("render 1 page");
    let pdf_15_a = engine
        .render_html_with(&make_html(15), &opts)
        .expect("render 15 pages run A");
    let pdf_15_b = engine
        .render_html_with(&make_html(15), &opts)
        .expect("render 15 pages run B");

    assert_eq!(
        pdf_15_a, pdf_15_b,
        "PDF output must be byte-for-byte deterministic"
    );
    // Without deduplication 15 copies would add > 14 * logo_len bytes.
    let growth = pdf_15_a.len().saturating_sub(pdf_1.len());
    assert!(
        growth < logo_len * 3,
        "15 repeated images should reuse XObject (1p={}B, 15p={}B, growth={}B, raw={}B)",
        pdf_1.len(),
        pdf_15_a.len(),
        growth,
        logo_len
    );
}

#[test]
fn repeated_inline_svg_renders_deterministically() {
    let mut sections = String::new();
    for i in 0..8 {
        let _ = write!(
            sections,
            "<div style='break-after: page;'><svg width='80' height='24' viewBox='0 0 80 24'><rect width='80' height='24' rx='4' fill='#2563eb'/><circle cx='12' cy='12' r='6' fill='#fff'/></svg><p>Slide {}</p></div>",
            i + 1
        );
    }
    let html = format!(
        "<!doctype html><html lang='en'><head><title>SVG</title><style>@page {{ size: 220pt 180pt; margin: 20pt; }}</style></head><body>{sections}</body></html>"
    );
    let engine = Engine::new();
    let a = engine.render_html(&html).expect("svg run A");
    let b = engine.render_html(&html).expect("svg run B");
    assert_eq!(a, b);
    assert!(a.starts_with(b"%PDF-"));
}

#[test]
fn display_contents_unwraps_in_flex_grid_table_and_inline() {
    let html = r#"<!doctype html>
<html lang="en">
<head>
  <style>
    @page { size: 400pt 400pt; margin: 20pt; }
    .contents { display: contents; color: #cc0000; }
    .flex { display: flex; gap: 10pt; }
    .grid { display: grid; grid-template-columns: 1fr 1fr; gap: 10pt; }
    .item { background: #eee; padding: 4pt; }
  </style>
</head>
<body>
  <div class="flex">
    <div class="contents">
      <div class="item">F1</div>
      <div class="item">F2</div>
    </div>
    <div class="item">F3</div>
  </div>
  <div class="grid">
    <div class="contents">
      <div class="item">G1</div>
      <div class="item">G2</div>
    </div>
  </div>
  <table>
    <div class="contents">
      <tr><td>T1</td><td>T2</td></tr>
    </div>
  </table>
  <p>Before <a class="contents" href="https://example.com"><span>linked text</span></a> after.</p>
</body>
</html>"#;

    let engine = Engine::new();
    let layout = engine
        .layout_html_with(html, &RenderOptions::default())
        .expect("layout display:contents");
    assert_eq!(layout.pages.len(), 1);

    // Check that at least one link fragment was preserved through `<a style="display:contents">`.
    let has_link = layout.pages[0].fragments.iter().any(|f| match &f.kind {
        FragmentKind::TextLine { runs, .. } => runs
            .iter()
            .any(|r| r.link_href.as_deref() == Some("https://example.com")),
        _ => false,
    });
    assert!(has_link, "link href must survive display: contents wrapper");

    // Verify F1, F2, F3 became direct flex items sharing the same row Y with increasing X.
    let find_text_xy = |needle: &str| -> (f32, f32) {
        layout.pages[0]
            .fragments
            .iter()
            .find_map(|f| match &f.kind {
                FragmentKind::TextLine { runs, .. } => runs
                    .iter()
                    .find(|r| r.text.trim() == needle)
                    .map(|r| (f.rect.x.raw() + r.x_offset.raw(), f.rect.y.raw())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing text fragment {needle:?}"))
    };
    let (f1_x, f1_y) = find_text_xy("F1");
    let (f2_x, f2_y) = find_text_xy("F2");
    let (f3_x, f3_y) = find_text_xy("F3");
    assert!(
        (f1_y - f2_y).abs() < 1.0 && (f2_y - f3_y).abs() < 1.0,
        "F1/F2/F3 must share a flex row Y (got y={f1_y}, {f2_y}, {f3_y})"
    );
    assert!(
        f1_x < f2_x && f2_x < f3_x,
        "F1/F2/F3 must have strictly increasing X (got x={f1_x}, {f2_x}, {f3_x})"
    );

    // Check that `display: contents` parses cleanly.
    let sheet = parse_stylesheet(".x { display: contents; }");
    assert_eq!(sheet.rules.len(), 1);
    let _ = Display::Contents;
}

#[test]
fn inline_flex_and_grid_shrink_to_fit() {
    let html = r#"<!doctype html>
<html lang="en">
<head>
  <style>
    @page { size: 400pt 200pt; margin: 20pt; }
    .pill { display: inline-flex; padding: 4pt; background: #ddeeff; }
    .mini { display: inline-grid; grid-template-columns: auto auto; gap: 4pt; padding: 4pt; background: #eeffdd; }
  </style>
</head>
<body>
  <div class="pill"><span>A</span><span>B</span></div>
  <div class="mini"><span>1</span><span>2</span></div>
</body>
</html>"#;
    let engine = Engine::new();
    let layout = engine
        .layout_html_with(html, &RenderOptions::default())
        .expect("layout inline-flex/grid");
    let bg_boxes: Vec<f32> = layout.pages[0]
        .fragments
        .iter()
        .filter(|f| matches!(f.kind, FragmentKind::Box { .. }))
        .map(|f| f.rect.width.raw())
        .collect();
    assert!(
        bg_boxes.len() >= 2,
        "expected background boxes for inline-flex and inline-grid"
    );
    for w in bg_boxes {
        assert!(
            w < 300.0,
            "inline-flex/inline-grid with width:auto must shrink-to-fit, got {w}pt"
        );
    }
}

#[test]
fn flex_grid_fragmentation_honors_child_breaks_and_avoid() {
    let html = r#"<!doctype html>
<html lang="en">
<head>
  <style>
    @page { size: 240pt 200pt; margin: 20pt; }
    .stack { display: flex; flex-direction: column; gap: 8pt; }
    .card { padding: 6pt; border: 1pt solid #333; background: #fafafa; }
    .avoid { break-inside: avoid; height: 90pt; }
    .forced { break-before: page; }
  </style>
</head>
<body>
  <div class="stack">
    <div class="card">Intro block that fills some vertical space.</div>
    <div class="card avoid">Card 1 (keep together)</div>
    <div class="card avoid">Card 2 (keep together)</div>
    <div class="card forced">Card 3 (forced new page)</div>
  </div>
</body>
</html>"#;
    let engine = Engine::new();
    let layout = engine
        .layout_html_with(html, &RenderOptions::default())
        .expect("layout fragmented flex");
    assert!(
        layout.pages.len() >= 3,
        "expected at least 3 pages due to break-inside:avoid + break-before:page, got {}",
        layout.pages.len()
    );
}

#[test]
fn counter_styles_level_3_end_to_end() {
    let html = r#"<!doctype html>
<html lang="en">
<head>
  <style>
    @page {
      size: 260pt 200pt;
      margin: 24pt;
      @bottom-center { content: "P " counter(page, custom-alpha); }
    }
    @counter-style custom-alpha {
      system: cyclic;
      symbols: "α" "β" "γ";
      prefix: "[";
      suffix: "] ";
    }
    ol.custom { list-style-type: custom-alpha; }
    ol.greek { list-style-type: lower-greek; }
    ol.cjk { list-style-type: cjk-decimal; }
    ol.arabic { list-style-type: arabic-indic; }
    ol.hebrew { list-style-type: hebrew; }
    .sec { counter-reset: s; }
    .sec::before { content: counter(s, custom-alpha) " "; }
  </style>
</head>
<body>
  <ol class="custom"><li>One</li><li>Two</li><li>Three</li><li>Four</li></ol>
  <ol class="greek"><li>Alpha</li><li>Beta</li></ol>
  <ol class="cjk"><li>One</li><li>Two</li></ol>
  <ol class="arabic"><li>One</li><li>Two</li></ol>
  <ol class="hebrew"><li>One</li><li>Two</li></ol>
  <div class="sec">Section</div>
</body>
</html>"#;
    let engine = Engine::new();
    let pdf = engine.render_html(html).expect("render counter styles");
    assert!(pdf.starts_with(b"%PDF-"));

    let sheet = parse_stylesheet("ol { list-style-type: custom-alpha; }");
    assert_eq!(sheet.rules.len(), 1);
    let _ = ListStyleType::Named("custom-alpha".into());
}

#[test]
fn print_typography_text_align_last_underline_offset_and_tab_size() {
    let html = r#"<!doctype html>
<html lang="en">
<head>
  <style>
    @page { size: 300pt 240pt; margin: 20pt; }
    p.right { text-align: left; text-align-last: right; font-size: 10pt; }
    p.center { text-align: left; text-align-last: center; font-size: 10pt; }
    p.u0 { text-decoration: underline; text-underline-offset: 0pt; font-size: 12pt; }
    p.u6 { text-decoration: underline; text-underline-offset: 6pt; font-size: 12pt; }
    pre.t4 { tab-size: 4; font-size: 9pt; }
  </style>
</head>
<body>
  <p class="right">Right aligned last line</p>
  <p class="center">Center aligned last line</p>
  <p class="u0">Baseline underline</p>
  <p class="u6">Offset underline</p>
  <pre class="t4">A&#9;B&#9;C</pre>
</body>
</html>"#;

    let engine = Engine::new();
    let layout = engine
        .layout_html_with(html, &RenderOptions::default())
        .expect("layout typography");
    let text_runs: Vec<_> = layout.pages[0]
        .fragments
        .iter()
        .filter_map(|f| match &f.kind {
            FragmentKind::TextLine { runs, .. } => {
                runs.first().map(|r| (f.rect.x.raw() + r.x_offset.raw(), r))
            }
            _ => None,
        })
        .collect();
    assert!(
        text_runs.len() >= 4,
        "expected glyph runs for test paragraphs"
    );

    // First paragraph (`right`) should have x > left margin (20pt).
    let (right_x, _) = text_runs[0];
    assert!(
        right_x > 80.0,
        "text-align-last: right should shift line rightward, got x={right_x}"
    );

    // Check underline offset difference between `u0` and `u6` (~6pt).
    let underlines: Vec<f32> = text_runs
        .iter()
        .filter_map(|(_, r)| r.decorations.underline.map(|u| u.y_offset.raw()))
        .collect();
    assert!(underlines.len() >= 2, "expected 2 underlined runs");
    assert!(
        (underlines[1] - underlines[0] - 6.0).abs() < 0.2,
        "expected underline offset delta ~6pt, got u0={} u1={}",
        underlines[0],
        underlines[1]
    );

    // Ensure CSS types are exported cleanly.
    let _ = TextAlignLast::Right;
    let _ = TextUnderlineOffset::Length(pagedom_css::Pt(6.0));
    let _ = TabSize::Number(4.0);
}

#[test]
fn combined_v06_fixture_passes_pdf_ua1_and_pdf_a3a_ua1() {
    let loader: Arc<dyn pagedom::ResourceLoader> =
        Arc::new(MemoryResourceLoader::new().with_resource("dot.png", minimal_1x1_png()));
    let html = r#"<!doctype html>
<html lang="en">
<head>
  <title>Pagedom v0.6.0 Conformance</title>
  <style>
    @page { size: 320pt 260pt; margin: 24pt; @bottom-center { content: counter(page); } }
    @counter-style step { system: cyclic; symbols: "1" "2" "3"; suffix: ") "; }
    ol { list-style-type: step; }
    .flex { display: flex; gap: 6pt; }
    .wrap { display: contents; }
    p { text-align: justify; text-align-last: left; text-underline-offset: 2pt; }
    pre { tab-size: 4; }
  </style>
</head>
<body>
  <h1>Release Report</h1>
  <div class="flex"><div class="wrap"><div>Alpha</div><div>Beta</div></div></div>
  <ol><li>First</li><li>Second</li></ol>
  <p><u>Underlined summary text</u> <img src="dot.png" width="8" height="8" alt="Dot"></p>
  <pre>Col1&#9;Col2</pre>
</body>
</html>"#;

    let engine = Engine::new();
    for standard in [PdfStandard::PdfUa1, PdfStandard::PdfA3aUa1] {
        let opts = RenderOptions {
            pdf_standard: standard,
            creation_date: Some(PdfDateTime::EPOCH),
            resource_loader: Some(Arc::clone(&loader)),
            ..RenderOptions::default()
        };
        let a = engine
            .render_html_with(html, &opts)
            .expect("conformant render A");
        let b = engine
            .render_html_with(html, &opts)
            .expect("conformant render B");
        assert_eq!(
            a, b,
            "conformance PDF must be deterministic for {standard:?}"
        );
        assert!(a.starts_with(b"%PDF-"));
    }
}

#[test]
fn svg_font_alias_end_to_end_without_system_fonts() {
    let candidates = [
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ];
    let Some(font_bytes) = candidates.iter().find_map(|p| std::fs::read(p).ok()) else {
        return;
    };

    let engine = Engine::new_without_system_fonts();
    engine.register_font_with_family(font_bytes, Some("BrandAlias"));

    let html = r#"<!doctype html>
<html lang="en">
<head>
  <title>SVG Font Alias</title>
  <style>
    @page { size: 240pt 160pt; margin: 20pt; }
    body { font-family: "BrandAlias", sans-serif; }
  </style>
</head>
<body>
  <svg width="160" height="40" viewBox="0 0 160 40" role="img" aria-label="Chart">
    <title>Chart</title>
    <text x="4" y="20" font-family="BrandAlias" font-size="14">Hello</text>
    <text x="4" y="36" style="font-family: BrandAlias" font-size="14">World</text>
  </svg>
</body>
</html>"#;

    let opts = RenderOptions {
        pdf_standard: PdfStandard::PdfUa1,
        creation_date: Some(PdfDateTime::EPOCH),
        ..RenderOptions::default()
    };
    let a = engine.render_html_with(html, &opts).expect("svg alias A");
    let b = engine.render_html_with(html, &opts).expect("svg alias B");
    assert_eq!(a, b);
    assert!(a.starts_with(b"%PDF-"));
    assert!(a.len() > 200);
}

#[test]
fn counter_style_extends_override_counters_and_target_counter_text() {
    let html = r##"<!doctype html>
<html lang="en">
<head>
  <style>
    @page { size: 300pt 220pt; margin: 20pt; }
    @counter-style custom-alpha { system: cyclic; symbols: "A" "B" "C"; suffix: ") "; }
    @counter-style paren-roman { system: extends lower-roman; prefix: "("; suffix: ") "; }
    @counter-style lower-roman { system: cyclic; symbols: "x" "y" "z"; prefix: "["; suffix: "] "; }
    .ext-test { counter-reset: e 4; }
    .ext-test::before { content: counter(e, paren-roman); }
    .ovr-test { list-style-type: lower-roman; }
    .nested { counter-reset: item 2; }
    .nested .inner { counter-reset: item 3; }
    .nested .inner::before { content: counters(item, ".", custom-alpha); }
    .toc a::after { content: " " target-counter(attr(href), page, custom-alpha); }
    .p2 { break-before: page; }
  </style>
</head>
<body>
  <div class="ext-test">Ext</div>
  <ol class="ovr-test"><li>One</li></ol>
  <div class="nested"><div class="inner">N</div></div>
  <div class="toc"><a href="#sec">Sec</a></div>
  <h2 id="sec" class="p2">Target</h2>
</body>
</html>"##;

    let engine = Engine::new();
    let layout = engine
        .layout_html_with(html, &RenderOptions::default())
        .expect("layout counter style text");
    let all_text: String = layout.pages[0]
        .fragments
        .iter()
        .filter_map(|f| match &f.kind {
            FragmentKind::TextLine { runs, .. } => {
                Some(runs.iter().map(|r| r.text.as_str()).collect::<String>())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        all_text.contains("xExt"),
        "extends lower-roman should inherit overridden lower-roman (4 -> cyclic idx 0 = x); got:\n{all_text}"
    );
    assert!(
        all_text.contains("[x]"),
        "author override of lower-roman should render [x]; got:\n{all_text}"
    );
    assert!(
        all_text.contains("B.C"),
        "counters() should join nested values as B.C; got:\n{all_text}"
    );
    assert!(
        all_text.contains("Sec B"),
        "target-counter() on page 2 should format as B; got:\n{all_text}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn typography_justify_last_line_multispan_tabs_and_flex_clone_slice() {
    let html_typo = r#"<!doctype html>
<html lang="en">
<head>
  <style>
    @page { size: 300pt 220pt; margin: 20pt; }
    p.just { text-align: left; text-align-last: justify; font-size: 10pt; margin: 0; }
    p.just-multi { text-align: justify; text-align-last: justify; font-size: 10pt; margin: 0; }
    pre.tabs { tab-size: 4; font-family: monospace; font-size: 10pt; margin: 0; }
  </style>
</head>
<body>
  <p class="just">One two three</p>
  <pre class="tabs">A&#9;B</pre>
  <pre class="tabs"><span>A</span>&#9;B</pre>
  <p class="just-multi">This is a longer paragraph that definitely wraps onto a second line with <b>styled</b> final words</p>
</body>
</html>"#;

    let engine = Engine::new();
    let layout = engine
        .layout_html_with(html_typo, &RenderOptions::default())
        .expect("layout typo");
    let lines: Vec<_> = layout.pages[0]
        .fragments
        .iter()
        .filter_map(|f| match &f.kind {
            FragmentKind::TextLine { runs, .. } => Some((f.rect.x.raw(), runs)),
            _ => None,
        })
        .collect();
    assert!(
        lines.len() >= 5,
        "expected >=5 text lines (1 single + 2 pre + >=2 wrapped justify), got {}",
        lines.len()
    );

    // `text-align-last: justify` should push right edge of "One two three" close to content width (260pt).
    let (just_lx, just_runs) = &lines[0];
    let last_run = just_runs.last().expect("last run");
    let right_edge = just_lx + last_run.x_offset.raw() + last_run.advance.raw();
    assert!(
        right_edge > 250.0,
        "text-align-last: justify should spread line toward 260pt, got right_edge={right_edge}"
    );

    // Multi-line + multi-run `text-align-last: justify` must also spread the wrapped last line
    // using run-local `text_range` offsets (not paragraph-wide byte offsets).
    let (multi_last_lx, multi_last_runs) = lines.last().expect("wrapped last line");
    let multi_last_run = multi_last_runs.last().expect("wrapped last run");
    let multi_right_edge =
        multi_last_lx + multi_last_run.x_offset.raw() + multi_last_run.advance.raw();
    assert!(
        multi_right_edge > 250.0,
        "multi-line text-align-last: justify should spread wrapped last line toward 260pt, got {multi_right_edge}"
    );

    // Multi-span `<pre><span>A</span>\tB</pre>` should match single-span `A\tB` advance for `B`.
    let b_pos = |line_x: f32, runs: &[pagedom_layout::ShapedGlyphRun]| -> f32 {
        runs.iter()
            .find_map(|r| {
                r.text.find('B').map(|bi| {
                    let mut x = line_x + r.x_offset.raw();
                    for g in &r.glyphs {
                        if g.text_range.start < bi {
                            x += g.x_advance;
                        }
                    }
                    x
                })
            })
            .expect("B glyph")
    };
    let b1 = b_pos(lines[1].0, lines[1].1);
    let b2 = b_pos(lines[2].0, lines[2].1);
    assert!(
        (b1 - b2).abs() < 1.0,
        "multi-span tab-size alignment mismatch: single={b1} multi={b2}"
    );

    // Fragmented flex container with `box-decoration-break: clone` + tall splittable vs avoid items.
    let mut tall = String::new();
    for i in 1..=20 {
        let _ = write!(tall, "<p style='margin:0; line-height:1.4;'>Line {i}</p>");
    }
    let html_flex = format!(
        r#"<!doctype html>
<html><head><style>
@page {{ size: 240pt 200pt; margin: 20pt; }}
.box {{ display: flex; flex-direction: column; gap: 6pt; border: 2pt solid #222; padding: 6pt; background: #f5f5f5; box-decoration-break: clone; }}
.avoid {{ break-inside: avoid; height: 60pt; }}
</style></head><body>
<div class="box">
  <div>{tall}</div>
  <div class="avoid">Atomic card</div>
</div>
</body></html>"#
    );
    let flex_layout = engine
        .layout_html_with(&html_flex, &RenderOptions::default())
        .expect("layout flex clone");
    assert!(
        flex_layout.pages.len() >= 2,
        "expected >=2 pages for tall splittable flex container"
    );
    let page1_has_line1 = flex_layout.pages[0]
        .fragments
        .iter()
        .any(|f| match &f.kind {
            FragmentKind::TextLine { runs, .. } => runs.iter().any(|r| r.text.contains("Line 1")),
            _ => false,
        });
    assert!(
        page1_has_line1,
        "tall splittable flex item must start on page 1 instead of leaving blank void"
    );
    for (pi, page) in flex_layout.pages.iter().enumerate() {
        let has_box = page
            .fragments
            .iter()
            .any(|f| matches!(f.kind, FragmentKind::Box { .. }));
        assert!(
            has_box,
            "box-decoration-break: clone must emit box slice on page {pi}"
        );
    }
}
