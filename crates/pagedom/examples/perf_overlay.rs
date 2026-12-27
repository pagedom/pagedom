//! Micro-benchmark for Step P6: 50-page `Document::overlay` watermark stamping.
//!
//! Run with:
//!   `cargo run --release -p pagedom --example perf_overlay`

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::time::Instant;

use pagedom::{Engine, OverlayMode, RenderOptions};

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn build_base_html(pages: usize) -> String {
    let mut sections = String::with_capacity(pages * 512);
    for p in 1..=pages {
        let cls = if p < pages { "sheet brk" } else { "sheet" };
        let _ = write!(
            sections,
            "<section class='{cls}'>\
               <h2>Quarterly Operations Statement — Page {p}</h2>\
               <p>Deterministic 50-page base document used to benchmark Document::overlay display-list cloning and serialization.</p>\
               <table>\
                 <thead><tr><th>Metric</th><th>Q1</th><th>Q2</th><th>Q3</th><th>Q4</th></tr></thead>\
                 <tbody>\
                   <tr><td>Throughput</td><td>12,400</td><td>14,150</td><td>15,820</td><td>17,290</td></tr>\
                   <tr><td>Latency (p95)</td><td>42 ms</td><td>38 ms</td><td>35 ms</td><td>31 ms</td></tr>\
                   <tr><td>Availability</td><td>99.95%</td><td>99.97%</td><td>99.98%</td><td>99.99%</td></tr>\
                 </tbody>\
               </table>\
             </section>"
        );
    }
    format!(
        "<!DOCTYPE html><html lang='en'><head><meta charset='utf-8'><title>Overlay Base</title><style>\
         @page {{ size: A4; margin: 18mm; }}\
         body {{ font-family: sans-serif; font-size: 9pt; color: #0f172a; margin: 0; }}\
         .brk {{ break-after: page; }}\
         h2 {{ font-size: 13pt; margin: 0 0 8pt 0; border-bottom: 1pt solid #cbd5e1; padding-bottom: 4pt; }}\
         table {{ width: 100%; border-collapse: collapse; margin-top: 10pt; }}\
         th, td {{ border: 0.5pt solid #cbd5e1; padding: 5pt 6pt; text-align: left; }}\
         th {{ background: #f1f5f9; }}\
         </style></head><body>{sections}</body></html>"
    )
}

fn build_watermark_html() -> &'static str {
    "<!DOCTYPE html><html lang='en'><head><meta charset='utf-8'><title>Watermark</title><style>\
     @page { size: A4; margin: 18mm; }\
     body { font-family: sans-serif; margin: 0; }\
     .wm { position: fixed; top: 320pt; left: 90pt; font-size: 48pt; font-weight: 700; color: rgba(185, 28, 28, 0.14); transform: rotate(-30deg); }\
     </style></head><body><div class='wm'>CONFIDENTIAL</div></body></html>"
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn main() {
    let pages = 50_usize;
    let runs = 10_usize;

    let engine = Engine::new();
    let opts = RenderOptions::default();

    let base_html = build_base_html(pages);
    let base_doc = engine
        .render_document_with(&base_html, &opts)
        .expect("render 50-page base document");
    let wm_doc = engine
        .render_document_with(build_watermark_html(), &opts)
        .expect("render watermark document");
    assert_eq!(base_doc.page_count(), pages);

    // Warm-up + reference hash.
    let warm_doc = base_doc
        .overlay(&wm_doc, OverlayMode::Foreground)
        .expect("warm overlay");
    let warm_pdf = warm_doc.to_pdf().expect("warm to_pdf");
    let expected_hash = fnv1a_64(&warm_pdf);
    let pdf_bytes = warm_pdf.len();

    let mut overlay_only_ms = Vec::with_capacity(runs);
    let mut overlay_plus_pdf_ms = Vec::with_capacity(runs);

    for _ in 0..runs {
        let t0 = Instant::now();
        let stamped = base_doc
            .overlay(&wm_doc, OverlayMode::Foreground)
            .expect("overlay");
        let t_ov = t0.elapsed().as_secs_f64() * 1000.0;
        let pdf = stamped.to_pdf().expect("to_pdf");
        let t_total = t0.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(
            fnv1a_64(&pdf),
            expected_hash,
            "Document::overlay PDF output must be deterministic"
        );
        overlay_only_ms.push(t_ov);
        overlay_plus_pdf_ms.push(t_total);
    }

    let med_ov = median(&mut overlay_only_ms);
    let med_total = median(&mut overlay_plus_pdf_ms);
    println!(
        "perf_overlay: pages={pages} runs={runs} overlay_median_ms={med_ov:.3} overlay_plus_pdf_median_ms={med_total:.3} bytes={pdf_bytes} fnv64={expected_hash:016x}"
    );
}
