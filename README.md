# Pagedom

[![CI](https://github.com/pagedom/pagedom/actions/workflows/ci.yml/badge.svg)](https://github.com/pagedom/pagedom/actions/workflows/ci.yml)
[![Playground](https://img.shields.io/badge/WASM%20Playground-Live%20Demo-0f4c81.svg)](https://pagedom.github.io/pagedom/)
[![crates.io](https://img.shields.io/crates/v/pagedom.svg)](https://crates.io/crates/pagedom)
[![docs.rs](https://docs.rs/pagedom/badge.svg)](https://docs.rs/pagedom)
[![PyPI](https://img.shields.io/pypi/v/pagedom.svg)](https://pypi.org/project/pagedom/)
[![npm](https://img.shields.io/npm/v/pagedom.svg)](https://www.npmjs.com/package/pagedom)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/pagedom/pagedom/blob/main/LICENSE-MIT)

**Pure-Rust, fragmentation-first HTML+CSS Paged Media to PDF engine.**

> **Pagedom** (*CSS `@page` + DOM*) is built from the ground up for crisp multi-page documents—invoices, financial reports, contracts, and books—with zero headless browsers or GTK/Pango/Cairo dependencies, byte-for-byte deterministic PDF output, ISO 14289-1 PDF/UA-1 accessibility tagging, ISO 19005 PDF/A-2a/2b/3a/3b (Factur-X), dual PDF/A-2a/3a + PDF/UA-1 & PDF/A-4/4f/4e archival conformance, native `/PageLabels`, structured preflight diagnostics, opt-in `ResourceLoader`/`url_fetcher` asset resolution, multi-page `Document` slicing/merging/overlay stamping, and strict untrusted-input resource budgets.

**[Try the Live WASM Playground](https://pagedom.github.io/pagedom/)** · **[WeasyPrint Migration Guide & Benchmarks](https://github.com/pagedom/pagedom/blob/main/docs/weasyprint-migration.md)** · **[Real-World Templates](https://github.com/pagedom/pagedom/blob/main/templates/README.md)**

## Packages

| Platform | Package | Install |
| :--- | :--- | :--- |
| **Rust (Library)** | [`pagedom`](https://crates.io/crates/pagedom) | `cargo add pagedom` |
| **CLI Binary** | [`pagedom-cli`](https://crates.io/crates/pagedom-cli) / [GitHub Releases](https://github.com/pagedom/pagedom/releases) | `cargo install pagedom-cli` |
| **Python (PyO3 `abi3`)** | [`pagedom`](https://pypi.org/project/pagedom/) | `pip install pagedom` |
| **JavaScript / TypeScript (WASM)** | [`pagedom`](https://www.npmjs.com/package/pagedom) | `npm install pagedom` |
| **Universal WASM (`raw-abi`)** | [`pagedom-wasm-*-raw-abi.wasm`](https://github.com/pagedom/pagedom/releases) | Zero-import WASM binary for `wasmtime`, `wazero`, `wasmer` |

## Architecture

```text
HTML + CSS Input
       │
       ▼
1. pagedom-dom          ──► Flat Arena DOM (Vec<Node>, typed NodeId, iterative depth & node budgets)
       │
       ▼
2. pagedom-css          ──► Indexed & Rayon-Parallel CSS / @page Paged Media Cascade (var(), calc())
       │
       ▼
3. pagedom-layout       ──► Fragmentation-First Layout (tables, Flexbox/Grid, media, @font-face, PDF/UA StructTree)
       │
       ▼
4. pagedom-paint        ──► Rayon-Parallel Per-Page Display List with Semantic & Artifact Tags
       │
       ▼
5. pagedom-pdf-backend  ──► Pure-Rust Krilla PDF Backend (subset fonts, SVG/PNG/JPEG, links, outlines, PDF/UA-1, XMP)
       │
       ▼
pagedom (crates.io / PyPI / npm WASM) + pagedom-cli (CLI & flamegraphs)
```

## Quick Start

### Rust
```bash
cargo add pagedom
```
```rust
use pagedom::{Engine, PdfStandard, RenderOptions};

// Fast standard PDF
let pdf_bytes: Vec<u8> = pagedom::render("<h1>Invoice #1042</h1><p>Total: $1,250.00</p>")?;

// Accessible PDF/UA-1 (ISO 14289-1) with XMP metadata
let engine = Engine::new();
let opts = RenderOptions {
    pdf_standard: PdfStandard::PdfUa1,
    ..RenderOptions::default()
};
let ua_pdf = engine.render_html_with(
    "<html lang='en'><head><title>Invoice #1042</title></head><body><h1>Invoice #1042</h1></body></html>",
    &opts,
)?;
```

### CLI (PDF/UA-1, Profiling & SVG Flamegraphs)
```bash
# Install from crates.io (or download a prebuilt binary from GitHub Releases)
cargo install pagedom-cli

# Render with PDF/UA-1 accessibility tagging and interactive SVG flamegraph
pagedom invoice.html -o invoice.pdf --pdf-ua --profile --flamegraph flame.svg
```

### Python (Drop-In WeasyPrint API via PyO3 `abi3` Wheel)
```bash
pip install pagedom
```
```python
from pagedom import HTML, CSS

pdf_bytes = HTML(string="<h1>Hello Pagedom</h1>").write_pdf()
HTML("invoice.html").write_pdf(
    "invoice.pdf",
    stylesheets=[CSS(string="@page { size: A4; }")],
    pdf_standard="pdf/ua-1",
    language="en",
)
```

### WebAssembly (Browser, Cloudflare Workers, Deno, Node.js, or Universal WASM)
```bash
npm install pagedom
```
```js
import init, { PagedomEngine } from "pagedom";

await init();
const engine = new PagedomEngine();
engine.registerFont(
  new Uint8Array(await fetch("/fonts/Inter.woff2").then((r) => r.arrayBuffer())),
);
engine.setPdfStandard("pdf/ua-1");
const pdfBytes = engine.renderHtml(
  "<html lang='en'><head><title>Report</title></head><body><h1>Hello WASM</h1></body></html>",
);
```
- **Bundlers (Vite / Webpack / Cloudflare Workers):** `import { PagedomEngine } from "pagedom/bundler";`
- **Node.js (CommonJS):** `const { PagedomEngine } = require("pagedom");`
- See [`crates/pagedom-wasm/README.md`](https://github.com/pagedom/pagedom/blob/main/crates/pagedom-wasm/README.md) for browser, Cloudflare Worker, and zero-import `raw-abi` examples.

## Guides, Templates & Live Playground

- **[Interactive WASM Playground](https://pagedom.github.io/pagedom/):** Edit HTML, extra CSS, and Factur-X XML directly in your browser with zero server round-trips, toggle `PDF/UA-1` / `PDF/A-2b` / `PDF/A-3b`, register custom fonts, and verify 2x SHA-256 determinism locally via `python scripts/build_playground.py`.
- **[WeasyPrint Migration Guide & Benchmarks](https://github.com/pagedom/pagedom/blob/main/docs/weasyprint-migration.md):** Drop-in Python API parity table, CSS Paged Media compatibility matrix, safe remote-asset patterns, and reproducible head-to-head benchmarks (`benchmarks/weasyprint_compare.py`).
- **[Real-World Templates](https://github.com/pagedom/pagedom/blob/main/templates/README.md):** Production HTML+CSS Paged Media templates for Factur-X/PDF/A-3b invoices, multi-page reports (ToC leaders, footnotes, repeating tables, SVG charts), CSS Grid resumes, and RTL/i18n documents.

## Design Pillars

1. **Fragmentation-First Pagination:** Native CSS Fragmentation Level 3 layout rather than slicing an infinite viewport after layout—supporting repeating `<thead>`/`<tfoot>`, rowspan-safe table splits, line-level `orphans`/`widows`, and all 16 `@page` margin boxes.
2. **Cache-Friendly Arenas & Rayon Parallelism:** Flat `Vec`-backed arenas with typed indices (`NodeId`), O(1) sibling indices, lock-free worker font contexts, and deterministic Rayon parallelism across selector matching, tables, margin boxes, painting, and batch rendering.
3. **Deterministic, Accessible & Safe:** `#![forbid(unsafe_code)]` across all 7 core Rust crates, byte-for-byte reproducible PDFs across `x86_64` and `wasm32`, ISO 14289-1 PDF/UA-1 structure trees + XMP metadata, hard resource budgets (`max_pages`, `max_dom_nodes`, `max_nesting_depth`), and fuzzing (`fuzz/` + adversarial stress tests).
4. **Spec-Driven & Measured:** Built-in stage profiler and SVG flamegraphs, multi-page visual-diff, golden baseline checks, and determinism regression benchmarking (`benchmarks/bench.py`).

## Workspace Crates

| Crate | Role |
| :--- | :--- |
| [`pagedom-dom`](https://github.com/pagedom/pagedom/tree/main/crates/pagedom-dom) | Flat-arena HTML5 DOM (`html5ever`) with iterative depth & node budgets |
| [`pagedom-css`](https://github.com/pagedom/pagedom/tree/main/crates/pagedom-css) | Indexed & parallel CSS Paged Media cascade, `var(--*)`, and dimensional `calc()`/`min()`/`max()`/`clamp()` |
| [`pagedom-layout`](https://github.com/pagedom/pagedom/tree/main/crates/pagedom-layout) | Fragmentation-first layout (`parley`, `taffy`), tables, `@font-face` (`wuff`), and PDF/UA `StructTree` |
| [`pagedom-paint`](https://github.com/pagedom/pagedom/tree/main/crates/pagedom-paint) | Parallel per-page display list builder with semantic & artifact tags |
| [`pagedom-pdf-backend`](https://github.com/pagedom/pagedom/tree/main/crates/pagedom-pdf-backend) | Deterministic `krilla` + `krilla-svg` PDF, links, outlines, XMP, and PDF/UA-1 emitter |
| [`pagedom`](https://github.com/pagedom/pagedom/tree/main/crates/pagedom) | Public Rust facade (`Engine`, `RenderOptions`, `RenderProfile`, `PdfStandard`) |
| [`pagedom-cli`](https://github.com/pagedom/pagedom/tree/main/crates/pagedom-cli) | `pagedom` CLI binary with PDF/UA-1, profiling, and interactive SVG flamegraphs |
| [`pagedom-py`](https://github.com/pagedom/pagedom/tree/main/crates/pagedom-py) | PyO3 `abi3-py39` native extension (`pagedom` on PyPI, `from pagedom import HTML`) |
| [`pagedom-wasm`](https://github.com/pagedom/pagedom/tree/main/crates/pagedom-wasm) | `wasm32-unknown-unknown` bindings (`pagedom` on npm + zero-import `raw-abi`) |

## License

Dual-licensed under either of [Apache License, Version 2.0](https://github.com/pagedom/pagedom/blob/main/LICENSE-APACHE) or [MIT License](https://github.com/pagedom/pagedom/blob/main/LICENSE-MIT) at your option.
