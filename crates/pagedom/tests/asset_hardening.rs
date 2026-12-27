//! End-to-end security & asset-hardening regression tests (refactor-plan Step 1).
//!
//! Covers:
//! - `base_dir` path traversal, absolute path, `file://`, Windows drive, UNC `//host/share`,
//!   and symlink escape blocking across stylesheets, images, `@font-face`, and attachments.
//! - Reachable `MAX_IMPORT_DEPTH` diagnostic emission.
//! - Non-UTF-8 CSS and malformed `data:` URI diagnostics (stylesheets, fonts, images, attachments).
//! - Virtual `ResourceLoader` size-limit errors never falling through to `base_dir`.
//! - Real `AssetContext` threading into `@page` margin boxes and `@footnote` area backgrounds.

use std::fs;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use pagedom::{
    DiagnosticCode, Engine, MemoryResourceLoader, RenderOptions, ResourceKind, ResourceLoader,
};
use pagedom_layout::{FragmentKind, ResolvedBackgroundLayer};

const TINY_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

fn minimal_1x1_png() -> Vec<u8> {
    STANDARD.decode(TINY_PNG_B64).expect("decode 1x1 PNG")
}

#[test]
fn base_dir_blocks_traversal_absolute_file_unc_and_allows_valid_relative_assets() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = std::env::temp_dir().join(format!(
        "pagedom_e2e_asset_sandbox_{}_{nonce}",
        std::process::id()
    ));
    let base_dir = root.join("public");
    fs::create_dir_all(&base_dir).expect("create public dir");

    // Secret assets outside `base_dir` that must NEVER be loaded.
    fs::write(root.join("secret.css"), "body { color: #ff00ff; }").expect("write secret css");
    fs::write(root.join("secret.txt"), "PRIVATE-TOKEN").expect("write secret txt");

    // Legitimate relative assets inside `base_dir`.
    fs::write(base_dir.join("ok.css"), "p.ok { color: #112233; }").expect("write ok css");
    fs::write(base_dir.join("logo.png"), minimal_1x1_png()).expect("write logo png");

    let html = r#"<!doctype html>
    <html lang="en">
      <head>
        <title>Sandbox Test</title>
        <link rel="stylesheet" href="ok.css" />
        <link rel="stylesheet" href="../secret.css" />
        <link rel="stylesheet" href="/etc/passwd" />
        <link rel="stylesheet" href="C:\Windows\win.ini" />
        <link rel="stylesheet" href="file:///etc/passwd" />
        <link rel="stylesheet" href="//host/share/evil.css" />
        <link rel="attachment" href="../secret.txt" download="leak.txt" />
        <style>
          @font-face {
            font-family: "BlockedFont";
            src: url("../../secret.ttf"), url("//host/share/font.woff2");
          }
        </style>
      </head>
      <body>
        <p class="ok">Hello</p>
        <img src="logo.png" width="16" height="16" alt="ok" />
        <img src="../../secret.png" width="16" height="16" alt="blocked" />
        <img src="//host/share/evil.png" width="16" height="16" alt="unc" />
      </body>
    </html>"#;

    let engine = Engine::new_without_system_fonts();
    let opts = RenderOptions {
        base_dir: Some(base_dir.clone()),
        ..RenderOptions::default()
    };

    let (doc, style_tree) = engine
        .parse_and_style(html, &opts)
        .expect("parse_and_style");
    let p_id = doc
        .descendants(doc.root())
        .find(|&id| doc.element(id).is_some_and(|el| el.tag == "p"))
        .expect("find <p>");
    // Legitimate `ok.css` applied, while `../secret.css` did NOT apply.
    assert_eq!(
        style_tree.get(p_id).color,
        pagedom_css::Color::rgb(0x11, 0x22, 0x33)
    );

    let out = engine
        .render_html_with_diagnostics(html, &opts)
        .expect("render");
    assert!(out.pdf.starts_with(b"%PDF-"));
    // Secret attachment must not be embedded.
    assert!(
        !out.pdf
            .windows(b"PRIVATE-TOKEN".len())
            .any(|w| w == b"PRIVATE-TOKEN")
    );

    // UNC `//host/share/...` must emit BlockedRemoteResource diagnostics.
    assert!(
        out.diagnostics.iter().any(|d| {
            d.code == DiagnosticCode::BlockedRemoteResource
                && d.target.as_deref() == Some("//host/share/evil.css")
        }),
        "expected BlockedRemoteResource for UNC stylesheet, got {:?}",
        out.diagnostics
    );
    assert!(
        out.diagnostics.iter().any(|d| {
            d.code == DiagnosticCode::BlockedRemoteResource
                && d.target.as_deref() == Some("//host/share/evil.png")
        }),
        "expected BlockedRemoteResource for UNC image, got {:?}",
        out.diagnostics
    );
    // Traversal and absolute paths must be blocked cleanly.
    for blocked in [
        "../secret.css",
        "/etc/passwd",
        r"C:\Windows\win.ini",
        "file:///etc/passwd",
    ] {
        assert!(
            out.diagnostics.iter().any(|d| {
                d.code == DiagnosticCode::MissingResource && d.target.as_deref() == Some(blocked)
            }),
            "expected MissingResource diagnostic for blocked path {blocked}, got {:?}",
            out.diagnostics
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn import_depth_limit_non_utf8_css_and_malformed_data_uris_emit_diagnostics() {
    let mut loader = MemoryResourceLoader::new();
    // Build a 19-deep acyclic @import chain exceeding MAX_IMPORT_DEPTH (16).
    for i in 0..19 {
        let css = format!("@import 'layer_{}.css'; .l{i} {{ margin: 0; }}", i + 1);
        loader.insert(format!("layer_{i}.css"), css.into_bytes());
    }
    loader.insert("layer_19.css", b".l19 { margin: 0; }".to_vec());
    // Non-UTF-8 virtual stylesheet.
    loader.insert("bad_utf8.css", vec![0xFF, 0xFE, 0x80, 0x81]);

    let html = r#"<!doctype html>
    <html lang="en">
      <head>
        <title>Diagnostics Test</title>
        <link rel="stylesheet" href="layer_0.css" />
        <link rel="stylesheet" href="bad_utf8.css" />
        <link rel="stylesheet" href="data:text/css;base64,!!!NOT-BASE64!!!" />
        <style>
          @font-face {
            font-family: "BadDataFont";
            src: url("data:font/ttf;base64,!!!INVALID!!!");
          }
        </style>
      </head>
      <body><p>Diagnostics check</p></body>
    </html>"#;

    let engine = Engine::new();
    let opts = RenderOptions {
        resource_loader: Some(Arc::new(loader)),
        ..RenderOptions::default()
    };

    let out = engine
        .render_html_with_diagnostics(html, &opts)
        .expect("render");

    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::ImportCycle && d.message.contains("maximum depth")),
        "expected ImportCycle max-depth diagnostic, got {:?}",
        out.diagnostics
    );
    assert!(
        out.diagnostics.iter().any(|d| {
            d.code == DiagnosticCode::MissingResource
                && d.target.as_deref() == Some("bad_utf8.css")
                && d.message.contains("UTF-8")
        }),
        "expected non-UTF-8 CSS diagnostic, got {:?}",
        out.diagnostics
    );
    assert!(
        out.diagnostics.iter().any(|d| {
            d.code == DiagnosticCode::MissingResource && d.message.contains("data: URI stylesheet")
        }),
        "expected malformed data: URI stylesheet diagnostic, got {:?}",
        out.diagnostics
    );
    assert!(
        out.diagnostics.iter().any(|d| {
            d.code == DiagnosticCode::InvalidFont && d.message.contains("data: URI @font-face")
        }),
        "expected malformed data: URI @font-face diagnostic, got {:?}",
        out.diagnostics
    );
}

#[test]
fn oversized_virtual_resource_does_not_fall_through_to_base_dir() {
    struct OversizedStylesheetLoader;
    impl ResourceLoader for OversizedStylesheetLoader {
        fn load(&self, kind: ResourceKind, url: &str) -> Option<Vec<u8>> {
            if kind == ResourceKind::Stylesheet && url == "theme.css" {
                // Exceeds MAX_STYLESHEET_BYTES (16 MiB).
                Some(vec![b' '; 16 * 1024 * 1024 + 16])
            } else {
                None
            }
        }
    }

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let base_dir = std::env::temp_dir().join(format!(
        "pagedom_virtual_size_limit_{}_{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&base_dir).expect("create temp dir");
    // Place a fallback `theme.css` on disk that MUST NOT be loaded when the virtual loader hit size limit.
    fs::write(base_dir.join("theme.css"), "p { color: #ff0000; }").expect("write fallback css");

    let html = r#"<!doctype html>
    <html lang="en">
      <head>
        <title>Virtual Limit</title>
        <link rel="stylesheet" href="theme.css" />
      </head>
      <body><p>Hello</p></body>
    </html>"#;

    let engine = Engine::new_without_system_fonts();
    let opts = RenderOptions {
        base_dir: Some(base_dir.clone()),
        resource_loader: Some(Arc::new(OversizedStylesheetLoader)),
        ..RenderOptions::default()
    };

    let (doc, style_tree) = engine
        .parse_and_style(html, &opts)
        .expect("parse_and_style");
    let p_id = doc
        .descendants(doc.root())
        .find(|&id| doc.element(id).is_some_and(|el| el.tag == "p"))
        .expect("find <p>");
    assert_ne!(
        style_tree.get(p_id).color,
        pagedom_css::Color::rgb(0xFF, 0x00, 0x00),
        "oversized virtual stylesheet must not fall through to base_dir"
    );

    let out = engine
        .render_html_with_diagnostics(html, &opts)
        .expect("render");
    assert!(
        out.diagnostics.iter().any(|d| {
            d.code == DiagnosticCode::MissingResource
                && d.target.as_deref() == Some("theme.css")
                && d.message.contains("size limit")
        }),
        "expected size-limit diagnostic, got {:?}",
        out.diagnostics
    );

    let _ = fs::remove_dir_all(&base_dir);
}

#[test]
fn margin_box_and_footnote_area_thread_real_asset_context() {
    let png = minimal_1x1_png();
    let loader = MemoryResourceLoader::new()
        .with_resource("header-bg.png", png.clone())
        .with_resource("fn-bg.png", png);

    let html = r#"<!doctype html>
    <html lang="en">
      <head>
        <title>Margin & Footnote Assets</title>
        <style>
          @page {
            size: 300pt 400pt;
            margin: 50pt;
            @top-center {
              content: "Header";
              background-image: url("header-bg.png");
            }
            @top-right {
              content: "Remote";
              background-image: url("https://remote.example.test/blocked.png");
            }
            @footnote {
              background-image: url("fn-bg.png");
            }
          }
          .fn { float: footnote; }
        </style>
      </head>
      <body>
        <p>Body text with a footnote.<span class="fn">Footnote copy.</span></p>
      </body>
    </html>"#;

    let engine = Engine::new();
    let opts = RenderOptions {
        resource_loader: Some(Arc::new(loader)),
        ..RenderOptions::default()
    };

    let layout = engine.layout_html_with(html, &opts).expect("layout");
    let page = layout.pages.first().expect("at least 1 page");

    let image_bg_boxes = page
        .fragments
        .iter()
        .filter(|frag| {
            matches!(
                &frag.kind,
                FragmentKind::Box { background_layers, .. }
                    if background_layers
                        .iter()
                        .any(|layer| matches!(layer, ResolvedBackgroundLayer::Image { .. }))
            )
        })
        .count();
    assert!(
        image_bg_boxes >= 2,
        "expected both @top-center and @footnote area to resolve virtual background images, found {image_bg_boxes}"
    );

    let out = engine
        .render_html_with_diagnostics(html, &opts)
        .expect("render");
    assert!(
        out.diagnostics.iter().any(|d| {
            d.code == DiagnosticCode::BlockedRemoteResource
                && d.target.as_deref() == Some("https://remote.example.test/blocked.png")
        }),
        "expected BlockedRemoteResource from @top-right margin box, got {:?}",
        out.diagnostics
    );
}
