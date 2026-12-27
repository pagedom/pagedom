//! Micro-benchmark for Step P6: 50 repeated renders reusing `CoreWasmEngine`
//! with 5 MiB of registered virtual resources.
//!
//! Run with:
//!   `cargo run --release --manifest-path crates/pagedom-wasm/Cargo.toml --no-default-features --example perf_wasm`

#![forbid(unsafe_code)]

use std::time::Instant;

use pagedom_wasm::CoreWasmEngine;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn minimal_1x1_png() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0xFC,
        0xCF, 0xC0, 0x50, 0x0F, 0x00, 0x04, 0x85, 0x01, 0x80, 0x84, 0xA9, 0x8C, 0x21, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

fn load_host_ttf() -> Vec<u8> {
    let candidates = [
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            return bytes;
        }
    }
    panic!("no host TrueType font found for perf_wasm benchmark");
}

fn main() {
    let renders = 50_usize;
    let mut engine = CoreWasmEngine::new();
    engine.register_font_with_family(load_host_ttf(), Some("BenchSans"));

    // Register 5 MiB of virtual resources (5 x 1 MiB blobs + logo PNG).
    for i in 0..5_u8 {
        let mut blob = vec![0_u8; 1024 * 1024];
        for (idx, byte) in blob.iter_mut().enumerate() {
            *byte = ((idx.wrapping_mul(31) ^ usize::from(i)) & 0xFF) as u8;
        }
        engine.register_resource(format!("bundle_{i}.bin"), blob);
    }
    engine.register_resource("logo.png", minimal_1x1_png());

    let html = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>WASM Repeated Render Benchmark</title>
  <style>
    @page { size: A4; margin: 18mm; }
    body { font-family: "BenchSans", sans-serif; font-size: 10pt; color: #0f172a; margin: 0; }
    .hdr { display: flex; align-items: center; gap: 8pt; border-bottom: 1pt solid #cbd5e1; padding-bottom: 6pt; }
    table { width: 100%; border-collapse: collapse; margin-top: 12pt; }
    th, td { border: 0.5pt solid #cbd5e1; padding: 5pt 6pt; text-align: left; }
    th { background: #f8fafc; }
  </style>
</head>
<body>
  <div class="hdr">
    <img src="logo.png" width="24" height="24" alt="Logo" />
    <h1>Invoice #INV-2026-0042</h1>
  </div>
  <p>Repeated render reusing a single CoreWasmEngine holding 5 MiB of registered virtual resources.</p>
  <table>
    <thead><tr><th>Item</th><th>Qty</th><th>Unit</th><th>Total</th></tr></thead>
    <tbody>
      <tr><td>Cloud Compute Tier A</td><td>4</td><td>$250.00</td><td>$1,000.00</td></tr>
      <tr><td>Deterministic PDF Pipeline</td><td>1</td><td>$500.00</td><td>$500.00</td></tr>
      <tr><td>Support SLA</td><td>1</td><td>$150.00</td><td>$150.00</td></tr>
    </tbody>
  </table>
</body>
</html>"#;

    // Warm-up + determinism reference.
    let (warm_pdf, _) = engine
        .render_profiled(html, Vec::new())
        .expect("warm render");
    let expected_hash = fnv1a_64(&warm_pdf);
    let pdf_bytes = warm_pdf.len();

    let mut per_render_ms = Vec::with_capacity(renders);
    let total_start = Instant::now();
    for _ in 0..renders {
        let t0 = Instant::now();
        let (pdf, _) = engine.render_profiled(html, Vec::new()).expect("render");
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            fnv1a_64(&pdf),
            expected_hash,
            "CoreWasmEngine repeated renders must be deterministic"
        );
        per_render_ms.push(elapsed);
    }
    let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
    per_render_ms.sort_by(f64::total_cmp);
    let med_ms = per_render_ms[per_render_ms.len() / 2];

    println!(
        "perf_wasm: renders={renders} resources_mib=5 total_ms={total_ms:.2} median_ms={med_ms:.3} bytes={pdf_bytes} fnv64={expected_hash:016x}"
    );
}
