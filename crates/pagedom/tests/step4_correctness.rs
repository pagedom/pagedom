use std::sync::Arc;

use pagedom::{
    DiagnosticCode, Document, Engine, OverlayMode, PdfAttachment, PdfDateTime, PdfStandard,
    RenderOptions,
};
use pagedom_css::Color;
use pagedom_layout::{FragmentKind, LayoutDocument, PageFragment, Rect};

fn layout(html: &str) -> LayoutDocument {
    Engine::new()
        .layout_html_with(html, &RenderOptions::default())
        .expect("layout")
}

/// `(rect, text)` of every text line on `page`, in paint order.
fn text_lines(page: &PageFragment) -> Vec<(Rect, String)> {
    page.fragments
        .iter()
        .filter_map(|f| match &f.kind {
            FragmentKind::TextLine { runs, .. } => {
                Some((f.rect, runs.iter().map(|r| r.text.as_str()).collect()))
            }
            _ => None,
        })
        .collect()
}

fn count_lines(page: &PageFragment, text: &str) -> usize {
    text_lines(page)
        .iter()
        .filter(|(_, t)| t.trim() == text)
        .count()
}

/// Border boxes painted with background `color`, in document order.
fn boxes_with_background(doc: &LayoutDocument, color: Color) -> Vec<Rect> {
    doc.pages
        .iter()
        .flat_map(|p| &p.fragments)
        .filter_map(|f| match &f.kind {
            FragmentKind::Box { background, .. } if *background == color => Some(f.rect),
            _ => None,
        })
        .collect()
}

fn assert_close(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() < 0.05,
        "{what}: expected {expected}, got {actual}"
    );
}

#[test]
fn slice_pages_duplicate_indices_remap_struct_nodes_cleanly() {
    let engine = Engine::new();
    let opts = RenderOptions {
        pdf_standard: PdfStandard::PdfUa1,
        creation_date: Some(PdfDateTime::EPOCH),
        ..RenderOptions::default()
    };
    let html = r#"<!doctype html><html lang="en"><head><title>Dup Slice</title></head><body><h1>One</h1><p style="break-before: page;">Two</p></body></html>"#;
    let doc = engine
        .render_document_with(html, &opts)
        .expect("render document");
    assert_eq!(doc.page_count(), 2);

    let dup = doc.slice_pages(&[0, 0, 1]).expect("slice duplicate pages");
    assert_eq!(dup.page_count(), 3);
    let pdf = dup.to_pdf().expect("emit duplicated pdf/ua");
    assert!(pdf.starts_with(b"%PDF-1."));
    let lossy = String::from_utf8_lossy(&pdf);
    assert!(lossy.contains("/Count 3"));
    assert!(lossy.contains("/StructTreeRoot"));
}

#[test]
fn merge_three_docs_dedups_attachments_and_promotes_pdf_ua_standards() {
    let engine = Engine::new();
    let make_opts = |std: PdfStandard, bytes: &[u8]| RenderOptions {
        pdf_standard: std,
        creation_date: Some(PdfDateTime::EPOCH),
        attachments: vec![
            PdfAttachment::from_shared("factur-x.xml", Arc::from(bytes))
                .with_mime_type("application/xml")
                .with_description("Factur-X invoice XML"),
        ],
        ..RenderOptions::default()
    };
    let html = r#"<!doctype html><html lang="en"><head><title>Doc</title></head><body><p>Hello</p></body></html>"#;
    let d1 = engine
        .render_document_with(html, &make_opts(PdfStandard::PdfA3a, b"<v1/>"))
        .expect("d1");
    let d2 = engine
        .render_document_with(html, &make_opts(PdfStandard::PdfUa1, b"<v2/>"))
        .expect("d2");
    let d3 = engine
        .render_document_with(html, &make_opts(PdfStandard::PdfA2aUa1, b"<v2/>"))
        .expect("d3");

    let merged = Document::merge(&[&d1, &d2, &d3]).expect("merge 3 docs");
    assert_eq!(merged.pdf_standard(), PdfStandard::PdfA3aUa1);
    let pdf = merged.to_pdf().expect("emit merged pdf");
    let lossy = String::from_utf8_lossy(&pdf);
    // Should have exactly 2 distinct files (v1 as factur-x.xml, v2 deduplicated as factur-x-2.xml, no -3).
    assert!(!lossy.contains("factur-x-3.xml"));

    // Symmetric promotion of PdfUa1 + PdfA2aUa1
    let u1 = engine
        .render_document_with(
            html,
            &RenderOptions {
                pdf_standard: PdfStandard::PdfUa1,
                creation_date: Some(PdfDateTime::EPOCH),
                ..RenderOptions::default()
            },
        )
        .expect("u1");
    let a2u1 = engine
        .render_document_with(
            html,
            &RenderOptions {
                pdf_standard: PdfStandard::PdfA2aUa1,
                creation_date: Some(PdfDateTime::EPOCH),
                ..RenderOptions::default()
            },
        )
        .expect("a2u1");
    assert_eq!(
        Document::merge(&[&u1, &a2u1])
            .expect("merge u1+a2u1")
            .pdf_standard(),
        PdfStandard::PdfA2aUa1
    );
    assert_eq!(
        Document::merge(&[&a2u1, &u1])
            .expect("merge a2u1+u1")
            .pdf_standard(),
        PdfStandard::PdfA2aUa1
    );
}

#[test]
fn overlay_merges_diagnostics() {
    let engine = Engine::new();
    let base = engine
        .render_document_with("<p>Base</p>", &RenderOptions::default())
        .expect("base");
    let wm = engine
        .render_document_with("<img src='missing-wm.png' />", &RenderOptions::default())
        .expect("wm");
    let combined = base.overlay(&wm, OverlayMode::Foreground).expect("overlay");
    assert!(
        combined
            .diagnostics()
            .iter()
            .any(|d| d.code == DiagnosticCode::MissingResource)
    );
}

#[test]
fn layout_step4_end_to_end_regressions() {
    let engine = Engine::new();

    // 1. Loose <td> children grouped into one row, box-sizing: border-box, break-after: left/right parity
    let html = r#"<!doctype html><html lang="en"><head><title>Step 4 Layout</title><style>
        @page { size: 200pt 200pt; margin: 10pt; }
        table { border-collapse: separate; border-spacing: 0; width: 120pt; box-sizing: border-box; padding: 10pt; }
        td { box-sizing: border-box; width: 50pt; padding: 5pt; }
        .min-wins { width: 40pt; min-width: 90pt; max-width: 60pt; height: 20pt; min-height: 50pt; max-height: 30pt; background: #eee; }
    </style></head><body>
        <table><td>A</td><td>B</td></table>
        <div class="min-wins"></div>
        <div style="break-before: right; height: 10pt;">Recto</div>
        <dl><dt>Term</dt><dd>Def</dd></dl>
        <div style="display: none;"><img src="hidden.png" /><h4>Skipped</h4></div>
        <meter min="0" max="100" low="30" high="70" optimum="10" value="80"></meter>
    </body></html>"#;
    let doc = engine
        .render_document_with(
            html,
            &RenderOptions {
                pdf_standard: PdfStandard::PdfUa1,
                creation_date: Some(PdfDateTime::EPOCH),
                ..RenderOptions::default()
            },
        )
        .expect("render layout regressions");
    // Page 1 has content; break-before: right from page 1 must insert blank page 2 and land on page 3!
    assert!(doc.page_count() >= 3, "got {} pages", doc.page_count());
    // Subtree display:none must not trigger missing-alt or skipped-heading diagnostics.
    assert!(
        !doc.diagnostics()
            .iter()
            .any(|d| d.message.contains("missing alt") || d.message.contains("skipped heading")),
        "unexpected a11y diagnostics: {:?}",
        doc.diagnostics()
    );
    let pdf = doc.to_pdf().expect("emit pdf");
    assert!(pdf.starts_with(b"%PDF-1."));
}

#[test]
fn table_row_counters_match_sequential_order_past_parallel_threshold() {
    let rows = "<tr><td></td></tr>".repeat(70);
    let html = format!(
        "<style>
            table {{ counter-reset: row; }}
            tr {{ counter-increment: row; }}
            td::before {{ content: counter(row); }}
        </style><table>{rows}</table><table>{rows}</table>"
    );
    let doc = layout(&html);
    let numbers: Vec<String> = doc
        .pages
        .iter()
        .flat_map(text_lines)
        .map(|(_, t)| t)
        .collect();
    // The second table restarts because each table resets the counter.
    let expected: Vec<String> = (1..=70).chain(1..=70).map(|n| n.to_string()).collect();
    assert_eq!(numbers[63], "64");
    assert_eq!(numbers, expected);
}

#[test]
fn nested_fixed_elements_render_once_on_every_page() {
    // Fixed boxes inside an absolute box: directly, below a static block, in a table cell, and
    // inside another fixed box. The absolute box is tried with and without a positioned ancestor.
    let nested = r#"<div style="position: absolute; top: 0; left: 0; width: 100pt;">
        <div style="position: fixed; top: 0;">Direct<div style="position: fixed; top: 20pt;">Inner</div></div>
        <div><div style="position: fixed; top: 40pt;">Deep</div></div>
        <table><tr><td><div style="position: fixed; top: 60pt;">Cell</div></td></tr></table>
    </div>"#;
    for wrapper in ["static", "relative"] {
        let doc = layout(&format!(
            r#"<style>@page {{ size: 200pt 200pt; margin: 10pt; }}</style>
            <div style="position: {wrapper}">{nested}<p>One</p></div>
            <p style="break-before: page">Two</p><p style="break-before: page">Three</p>"#
        ));
        assert_eq!(doc.pages.len(), 3);
        for (idx, page) in doc.pages.iter().enumerate() {
            for text in ["Direct", "Inner", "Deep", "Cell"] {
                assert_eq!(
                    count_lines(page, text),
                    1,
                    "{text} on page {idx} ({wrapper})"
                );
            }
        }
    }
}

#[test]
fn body_aria_label_is_alternate_text_not_replacement_text() {
    let doc = Engine::new()
        .layout_html_with(
            r#"<html lang="en"><body aria-label="Report"><p>Content</p></body></html>"#,
            &RenderOptions {
                pdf_standard: PdfStandard::PdfUa1,
                ..RenderOptions::default()
            },
        )
        .expect("layout");
    let root = &doc.struct_tree.nodes[0];
    assert_eq!(root.alt_text.as_deref(), Some("Report"));
    assert_eq!(root.actual_text, None);
}

#[test]
fn percentage_width_range_thumb_tracks_actual_width() {
    for (value, ratio) in [(0, 0.0), (50, 0.5), (100, 1.0)] {
        let doc = layout(&format!(
            r#"<style>@page {{ size: 320pt 200pt; margin: 10pt; }} body {{ margin: 0; }}
                input {{ width: 100%; margin: 0; padding: 0; border: 0; }}</style>
            <input type="range" min="0" max="100" value="{value}">"#
        ));
        // The thumb is the only box with a white border.
        let thumb = doc.pages[0]
            .fragments
            .iter()
            .find(|f| matches!(&f.kind, FragmentKind::Box { borders, .. } if borders.left.color == Color::WHITE && borders.left.width.raw() > 0.0))
            .expect("thumb");
        assert_close(
            thumb.rect.x.raw(),
            10.0 + ratio * (300.0 - 8.0),
            "thumb x offset",
        );
    }
}

#[test]
fn box_sizing_and_min_over_max_resolve_to_exact_geometry() {
    let doc = layout(
        r#"<style>
            @page { size: 400pt 400pt; margin: 10pt; } body { margin: 0; }
            table { border-collapse: separate; border-spacing: 0; }
            .border { box-sizing: border-box; width: 120pt; padding: 10pt; background: #010000; }
            .content { box-sizing: content-box; width: 120pt; padding: 10pt; background: #020000; }
            .auto td { box-sizing: border-box; width: 50pt; padding: 5pt; background: #030000; }
            .min { width: 40pt; min-width: 90pt; max-width: 60pt;
                   height: 20pt; min-height: 50pt; max-height: 30pt; background: #040000; }
        </style>
        <table class="border"><tr><td>A</td></tr></table>
        <table class="content"><tr><td>A</td></tr></table>
        <table class="auto"><tr><td>A</td><td>B</td></tr></table>
        <div class="min"></div>"#,
    );
    let only = |r: u8, count: usize| {
        let found = boxes_with_background(&doc, Color::rgb(r, 0, 0));
        assert_eq!(found.len(), count, "boxes for #{r:02}0000: {found:?}");
        found
    };
    assert_close(only(1, 1)[0].width.raw(), 120.0, "border-box table width");
    assert_close(only(2, 1)[0].width.raw(), 140.0, "content-box table width");
    for cell in only(3, 2) {
        assert_close(cell.width.raw(), 50.0, "border-box cell width");
    }
    let min = only(4, 1)[0];
    assert_close(min.width.raw(), 90.0, "min-width beats max-width");
    assert_close(min.height.raw(), 50.0, "min-height beats max-height");
}

#[test]
fn multicol_propagates_running_strings_toc_and_fixed_elements() {
    let doc = layout(
        r##"<style>
            @page { size: 300pt 200pt; margin: 30pt; @top-center { content: string(chap); } }
            .cols { column-count: 2; }
            h2 { string-set: chap content(); font-size: 12pt; }
            a::after { content: " p" target-counter(attr(href), page); }
        </style>
        <div class="cols">
            <a href="#two">Ref</a>
            <h2>Alpha</h2>
            <div style="position: fixed; bottom: 0;">Stamp</div>
        </div>
        <div class="cols" style="break-before: page"><h2 id="two">Beta</h2></div>"##,
    );
    assert_eq!(doc.pages.len(), 2);
    for (page, chapter) in doc.pages.iter().zip(["Alpha", "Beta"]) {
        // Once as the heading, once in the margin box.
        assert_eq!(count_lines(page, chapter), 2, "{chapter} running header");
        assert_eq!(count_lines(page, "Stamp"), 1, "fixed on {chapter} page");
    }
    let first: Vec<String> = text_lines(&doc.pages[0])
        .into_iter()
        .map(|(_, t)| t)
        .collect();
    assert!(first.iter().any(|t| t.trim() == "Ref p2"), "{first:?}");
}

#[test]
fn preserved_tabs_advance_to_tab_stops_across_spans() {
    let doc = layout("<pre>a\tb\nab<span>\tc</span>\n12345678\td</pre>");
    let lines: Vec<String> = text_lines(&doc.pages[0])
        .into_iter()
        .map(|(_, t)| t.trim_end().to_owned())
        .collect();
    assert_eq!(lines, ["a       b", "ab      c", "12345678        d"]);
}

#[test]
fn text_align_last_applies_to_final_line_after_hyphenation() {
    let doc = layout(
        r#"<html lang="en"><style>
            @page { size: 90pt 400pt; margin: 10pt; } body { margin: 0; }
            p { margin: 0; font-size: 12pt; hyphens: auto; text-align: justify; text-align-last: right; }
        </style><p>Internationalization characterization responsibilities notwithstanding documentation go</p></html>"#,
    );
    let lines: Vec<(f32, String)> = doc.pages[0]
        .fragments
        .iter()
        .filter_map(|f| match &f.kind {
            FragmentKind::TextLine { runs, .. } => {
                let start = runs
                    .iter()
                    .map(|r| r.x_offset.raw())
                    .fold(f32::INFINITY, f32::min);
                Some((start, runs.iter().map(|r| r.text.as_str()).collect()))
            }
            _ => None,
        })
        .collect();
    assert!(
        lines
            .iter()
            .any(|(_, t)| t.trim_end().ends_with(['-', '\u{2010}'])),
        "expected hyphenated lines: {lines:?}"
    );
    let (last, rest) = lines.split_last().expect("lines");
    assert!(last.0 > 1.0, "last line must be right-aligned: {lines:?}");
    for (start, text) in rest {
        assert_close(*start, 0.0, text);
    }
}

#[test]
fn min_beats_max_for_floats_and_bottom_anchored_absolutes() {
    let doc = layout(
        r#"<style>
            @page { size: 400pt 400pt; margin: 10pt; } body { margin: 0; }
            div { width: 40pt; min-width: 90pt; max-width: 60pt;
                  height: 20pt; min-height: 50pt; max-height: 30pt; }
            .float { float: left; background: #010000; }
            .abs { position: absolute; left: 0; bottom: 0; background: #020000; }
        </style><div class="float"></div><div class="abs"></div>"#,
    );
    for r in [1, 2] {
        let found = boxes_with_background(&doc, Color::rgb(r, 0, 0));
        assert_eq!(found.len(), 1);
        assert_close(found[0].width.raw(), 90.0, "min-width beats max-width");
        assert_close(found[0].height.raw(), 50.0, "min-height beats max-height");
        if r == 2 {
            // The resolved height also places a `bottom`-anchored box.
            assert_close(found[0].y.raw(), 340.0, "bottom-anchored y");
        }
    }
}
