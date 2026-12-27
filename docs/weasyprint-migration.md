# Migrating from WeasyPrint to Pagedom

Pagedom ships a **drop-in WeasyPrint-compatible Python API** (`from pagedom import HTML, CSS`) backed by a pure-Rust, fragmentation-first HTML+CSS Paged Media engine (`pagedom` PyO3 `abi3-py39` wheel).

Migrating replaces WeasyPrint's native GTK / Pango / Cairo / GLib / HarfBuzz / GDK-Pixbuf stack with a single self-contained wheel—eliminating container OS package drift while adding deterministic byte-for-byte PDFs, explicit untrusted-HTML budgets, GIL-released parallelism, and built-in PDF/UA-1 & PDF/A-2b/3b (Factur-X) conformance.

---

## 1. Quick Drop-In Swap

### Install

```bash
# Before (also required libpango, libcairo, libgdk-pixbuf, libffi, etc. in Docker)
# pip install weasyprint

# After (zero OS graphics libraries required)
pip install pagedom
```

### Code Change

```python
# Before (WeasyPrint)
# from weasyprint import HTML, CSS

# After (Pagedom)
from pagedom import HTML, CSS

# Render an HTML string to PDF bytes (e.g. FastAPI / Django / Flask HTTP response)
pdf_bytes = HTML(string="<h1>Invoice #1042</h1><p>Total: €1,250.00</p>").write_pdf()

# Render a file with extra CSS stylesheets directly to disk
HTML("invoice.html").write_pdf(
    "invoice.pdf",
    stylesheets=[CSS(string="@page { size: A4; margin: 18mm; }")],
)
```

### Production Server Pattern (Reuse `Engine` & Parallel Batching)

For web services (FastAPI, Gunicorn, Celery) or high-volume invoice pipelines, instantiate a single `Engine` once per worker process so the font database and Rayon worker pool are reused across requests with the Python GIL released:

```python
from pagedom import Attachment, Engine, HTML

engine = Engine(max_dom_nodes=100_000, max_pages=500, max_nesting_depth=64)

# Single request (GIL released during Rust parse/layout/paint/PDF emit)
pdf_bytes = HTML(string=invoice_html, base_url="/srv/templates").write_pdf(
    engine=engine,
    pdf_standard="pdf/a-3b",
    creation_date="2026-12-22T10:00:00Z",
    attachments=[Attachment.factur_x(factur_x_xml_bytes)],
)

# High-throughput batch generation across all CPU cores via Rayon
pdfs: list[bytes] = engine.render_batch(
    invoice_html_list,
    pdf_standard="pdf/ua-1",
    language="en",
)
```

---

## 2. Python API Parity Reference

| Feature / Call | WeasyPrint | Pagedom (`pagedom`) | Notes |
| :--- | :--- | :--- | :--- |
| HTML from file path | `HTML("doc.html")` / `HTML(filename=...)` | `HTML("doc.html")` / `HTML(filename=...)` | Drop-in compatible; sets `base_dir` from file parent automatically |
| HTML from string / bytes | `HTML(string=...)` | `HTML(string=...)` | Accepts `str` or `bytes` with `encoding="utf-8"` |
| HTML from file-like object | `HTML(file_obj=...)` | `HTML(file_obj=...)` | Accepts text or binary `IO` objects |
| Relative asset base path | `HTML(..., base_url="/app/assets")` | `HTML(..., base_url="/app/assets")` | Accepts local paths or `file://` URIs; enforces opt-in filesystem isolation |
| Extra stylesheets | `CSS("print.css")` / `CSS(string=...)` | `CSS("print.css")` / `CSS(string=...)` | Also accepts raw CSS strings or `Path` objects inside `stylesheets=[...]` |
| Output to bytes / file / `BytesIO` | `write_pdf()` / `write_pdf("out.pdf")` / `write_pdf(buf)` | `write_pdf()` / `write_pdf("out.pdf")` / `write_pdf(buf)` | Identical overload semantics |
| Archival & accessible PDF profiles | `pdf_variant="pdf/ua-1"`, `"pdf/a-3b"`, ... | `pdf_standard="pdf/ua-1"`, `"pdf/a-2a"`, `"pdf/a-2b"`, `"pdf/a-2a+ua-1"`, `"pdf/a-3a"`, `"pdf/a-3b"`, `"pdf/a-3a+ua-1"`, `"pdf/a-4"`, `"pdf/a-4f"`, `"pdf/a-4e"`, `"tagged"` | Validated natively by `krilla 0.8.2` (including simultaneous PDF/A-2a/3a + PDF/UA-1 and PDF 2.0 archival profiles) |
| Embedded attachments / Factur-X | `Attachment(...)` + `attachments=[...]` | `Attachment(...)`, `Attachment.factur_x(xml)`, `Attachment.zugferd(xml)` | Also supports declarative `<link rel="attachment">` in HTML |
| Document metadata | HTML `<meta>` / `<title>` | HTML `<meta>` + explicit `title=`, `language=`, `author=`, `description=`, `creation_date=` | Deterministic `creation_date` (or `<meta name="dcterms.created">`) |
| Multi-tenant resource limits | Not built-in | `max_dom_nodes`, `max_pages`, `max_nesting_depth` | Hard budgets prevent untrusted HTML DoS |
| Parallel batch rendering | External multiprocessing | `engine.render_batch(htmls, ...)` | Lock-free Rayon parallelism with GIL released |
| Stage timing & profiling | External profiling | `HTML(...).render_profiled(...)` / `pagedom --profile --flamegraph` | Microsecond breakdown + interactive SVG flamegraphs |
| Custom `url_fetcher` / in-memory resources | Fetches `http://` & `https://` by default | **Offline-by-default**, with opt-in `Engine.register_resource(url, data)` / `clear_resources()`, per-call `resources={...}`, and WeasyPrint-compatible `url_fetcher=` callback | SSRF-safe by default; engine-registered resources are `Arc`-shared across renders with zero per-call FFI copies; `url_fetcher` accepts `bytes`, `str`, `dict` (`string`/`file_obj`), or file-like objects |
| Intermediate `Document` object | `doc = HTML(...).render(); doc.pages` | `doc = HTML(...).render()` → `Document` (`pages`, `bookmarks`, `diagnostics`, `copy(pages=...)`, `overlay(other, background=...)`, `write_pdf()`, `Document.merge(docs)`) | Supports page slicing, reordering, multi-document merging, background/foreground stamping, and preflight diagnostics |

### Handling Remote Assets

Unlike WeasyPrint, Pagedom **never makes implicit outbound HTTP/HTTPS requests** during rendering—preventing Server-Side Request Forgery (SSRF) when rendering user-supplied templates.

If your WeasyPrint templates reference external images, stylesheets, `@import`, `@font-face` fonts, or `<link rel="attachment">` assets, choose one of four safe opt-in patterns:

1. **In-memory resources (zero GIL overhead):** Register shared assets once via `engine.register_resource("logo.svg", svg_bytes)` (zero-copy `Arc`-shared across renders) or pass per-call `resources={"theme.css": css_bytes, "logo.svg": svg_bytes}` to `HTML(...)`, `Engine.render(...)`, or `render(...)` (queried before `base_url` without touching the filesystem or network).
2. **WeasyPrint-compatible `url_fetcher` callback:** Pass `url_fetcher=my_fetcher` to `HTML(...)` or `Engine.render(...)` with your own host allowlist or object-store lookup; return `bytes`, `str`, `{"string": ...}`, `{"file_obj": ...}`, or `None` to fall back.
3. **Local asset directory (`base_url`):** Keep templates, images (PNG/JPEG/WebP/SVG), stylesheets, and fonts on disk and pass `base_url="/path/to/assets"`.
4. **Inline `data:` URIs:** Embed dynamic charts/logos or fonts as `data:image/png;base64,...`, inline `<svg>`, `data:text/css;base64,...`, or `@font-face` `data:` URIs.

---

## 3. CSS Paged Media & Layout Compatibility

| Capability | Status in Pagedom | Migration Notes |
| :--- | :---: | :--- |
| `@page` size, orientation, margins, `:first`, `:left`, `:right`, `:blank`, named pages | Full | Works directly with WeasyPrint `@page` stylesheets |
| All 16 `@page` margin boxes (`@top-left` .. `@bottom-right-corner`) | Full | Supports `counter(page)`, `counter(pages)`, `string()`, `element()` |
| Running headers/footers (`position: running(...)`, `element()`, `string-set`) | Full | Drop-in compatible |
| Generated ToC (`target-counter()`, `target-counters()`, `target-text()`, `leader()`) | Full | Standard CSS GCPM syntax; emits clickable internal `#id` PDF links |
| CSS GCPM footnotes (`@page { @footnote { ... } }`, `float: footnote`, `::footnote-call`, `::footnote-marker`) | Full | Anchored at page bottom with call/body co-pagination |
| Pagination control (`break-before`, `break-after`, `break-inside: avoid`, `orphans`, `widows`) | Full | Legacy `page-break-*` aliases also supported |
| Tables (`border-collapse`, `empty-cells`, `colspan`/`rowspan`, repeating `<thead>`/`<tfoot>`, `auto`/`fixed` layout) | Full | Fragmentation-first rowspan-safe splitting and `empty-cells: hide` |
| Flexbox, CSS Grid & `display: contents` (`grid-template-areas`, `grid-area`, `place-items`/`place-content`/`place-self`, `aspect-ratio`, `inline-flex`, `inline-grid`) | Full | Backed by `taffy` with `TaffySession` caching, named grid areas, box-alignment shorthands, child `break-before`/`break-after`/`break-inside: avoid` pagination, and `display: contents` unwrapping |
| Multi-column layout (`column-count`, `column-width`, `columns`, `column-gap`, `column-rule`, `column-span: all`, `column-fill: auto/balance`) | Full | RTL column order, balanced height search, and cross-page fragmentation |
| Floats (`float: left/right`, `clear: left/right/both`) & Positioning (`relative`, `absolute`, `fixed`, `z-index`) | Full | `position: fixed` repeats across pages with PDF/UA artifact tagging |
| Modern CSS Selectors, `@container`, `@property`, `@layer`, `@supports` & Nesting (`:has`, `:not`, `:is`, `:where`, `[attr^=$=*~=|= i/s]`, `:nth-of-type`, `:empty`, `&` nesting) | Full | Selectors 4 specificity, `@property` typed custom properties (`inherits: false`, `initial-value`), `@supports selector(...)`, layout-integrated `@container` size queries, & `@layer` precedence |
| CSS Variables (`--*`, `var()`), Units & Math (`calc()`, `min()`, `max()`, `clamp()`, `pc`, `Q`, `ch`, `ex`, `lh`, `rlh`, `vw`, `vh`, `vmin`, `vmax`, `min-content`, `max-content`, `fit-content`) | Full | Resolves `vw`/`vh`/`vmin`/`vmax` against active `@page` content area and `lh`/`rlh` against computed line-height |
| CSS Color 4 & 5 (`hsl()`, `hwb()`, `oklab()`, `oklch()`, `lab()`, `lch()`, `from <color>` relative colors, `color-mix()`, `light-dark()`, `color-scheme`) | Full | Full perceptual space conversions, relative channel math (`calc()`), hue interpolation, & light/dark scheme resolution |
| Typography (`@font-face` TTF/OTF/TTC/WOFF/WOFF2, `@counter-style`, `::before`/`::after`, `::first-letter`/`::first-line`, `hyphens`, `font-variant-numeric`, `font-feature-settings`, `font-variation-settings`, `text-shadow`, `text-align-last`, `text-underline-offset`, `tab-size`, `word-spacing`, `text-overflow: ellipsis`, `line-clamp` / `-webkit-line-clamp`, `text-wrap: balance / nowrap`) | Full | Pure-Rust `parley` + `wuff` + Knuth-Liang hyphenation (`en`, `de`, `fr`, `es`, `it`, `nl`, `pt`) + CSS Counter Styles L3 + balanced headline wrapping |
| Pre-press & CMYK (`@page { bleed; marks: crop cross; }`, `device-cmyk()`) | Full | Native `/TrimBox`/`/BleedBox`/vector marks & `DeviceCMYK` (auto sRGB fallback in PDF/A) |
| Visual effects (`linear`/`radial`/`conic-gradient`, multi-layer backgrounds, `background-clip`, `background-origin`, `box-shadow`, `box-decoration-break: clone`, `outline`, `clip-path`, `filter`, `mix-blend-mode`, `opacity`, `overflow: hidden`, 2D `transform` + `translate`/`scale`/`rotate`) | Full | Native PDF blend modes, vector shadings, clipping, vector CSS `filter` color matrices & artifact `drop-shadow()`, and CSS Transforms L2 individual transforms |
| Images & Vector Graphics (PNG, JPEG, WebP VP8/VP8L, inline & file SVG, `object-fit`, `object-position`) | Full | Pure-Rust decoders + native vector `krilla-svg`, CSS `currentColor`/`var()`/`fill`/`stroke` & offline `<svg><image>` resolution, per-document XObject deduplication, and `@font-face` SVG family aliases |
| RTL / BiDi & Logical Properties (`dir="rtl/auto"`, `<bdi>`, `<bdo>`, `inline-size`/`block-size`, `margin/padding/inset/border-inline/block`, logical border radii, Arabic/Hebrew/CJK) | Full | Direction-aware logical properties and PDF `/ViewerPreferences /Direction /R2L` |
| External `<link rel="stylesheet">` & recursive `@import` | Local, `data:`, & `ResourceLoader` | Preserves cascade order, `@media print`, and cycle protection |
| PDF Bookmarks (`/Outlines`) | Full | Automatic from `<h1>`–`<h6>` plus CSS `bookmark-level`/`bookmark-label`/`bookmark-state` and `-weasy-bookmark-*` aliases |
| HTML Form Controls (`<input>`, `<textarea>`, `<select>`, `<progress>`, `<meter>`, `<fieldset>`) | Static print | Crisp print rendering; interactive PDF AcroForms are not supported |

### Key Differences to Check During Migration

1. **`pdf_variant` → `pdf_standard`:** Rename `write_pdf(pdf_variant="pdf/a-3b")` to `write_pdf(pdf_standard="pdf/a-3b")`.
2. **Deterministic Dates for PDF/A:** Under `pdf/a-2a`, `pdf/a-2b`, `pdf/a-3a`, `pdf/a-3b`, and `pdf/a-4*`, pass `creation_date="2026-12-22T10:00:00Z"` or include `<meta name="dcterms.created" content="...">` so generated PDFs remain byte-for-byte deterministic (if omitted, Pagedom falls back to a deterministic epoch timestamp).
3. **Font Availability Across OSes:** For guaranteed identical rendering across developer laptops, Linux containers, and WebAssembly, register explicit `.ttf`/`.otf`/`.woff2` fonts via `Engine.register_font(...)` or embed `@font-face` rules instead of relying on host OS defaults.
4. **Strict PDF/UA-1 Validation:** When `pdf_standard="pdf/ua-1"` (or `pdf/a-2a` / `pdf/a-3a`) is enabled, Pagedom enforces ISO 14289-1 requirements (e.g., `<html lang="...">`, non-empty `<title>`, `alt` text on informative images / `<title>` on inline `<svg>`, non-skipped heading hierarchy).

---

## 4. Reproducible Benchmarks

All measurements below were collected on the same machine using [`benchmarks/weasyprint_compare.py`](../benchmarks/weasyprint_compare.py) via [`.github/workflows/benchmark.yml`](../.github/workflows/benchmark.yml):

- **Environment:** Linux 7.0.0 (`x86_64`, GitHub Actions `ubuntu-latest`), 4 vCPUs (AMD EPYC 7763), Python 3.12.16 (`fonts-dejavu-core` + `fonts-wqy-zenhei`)
- **Versions:** Pagedom `0.9.0` (PyO3 release wheel, reused `Engine()`) vs. WeasyPrint `70.0`
- **Methodology:** 1 warm-up render followed by 3 measured wall-clock runs (median reported; 1 measured run for `>100 KiB` documents such as the 114-page ledger `02_financial_report.html` and large stress fixtures). Python-heap peak memory (`tracemalloc`) is measured in a **separate pass** after timing so allocation tracing never distorts wall-clock latency.

### Single-Document Warm Latency (Corpus & Real-World Templates)

| Document | Pagedom (ms) | WeasyPrint (ms) | Speedup | Pagedom Py Heap* | WeasyPrint Py Heap* | Pages (P / W) | Pagedom Deterministic |
| :--- | ---: | ---: | ---: | ---: | ---: | :---: | :---: |
| `corpus/01_invoice.html` | 3.38 | 72.65 | **21.49x** | 29.2 KiB | 2,505.4 KiB | 1 / 1 | yes |
| `corpus/02_financial_report.html` (2,600 rows) | 217.36 | 17,502.08 | **80.52x** | 407.5 KiB | 290,856.2 KiB | 114 / 105 | yes |
| `corpus/03_resume_flex.html` | 3.95 | 122.68 | **31.06x** | 29.4 KiB | 2,320.1 KiB | 1 / 1 | yes |
| `corpus/04_contract_paged.html` | 3.42 | 53.27 | **15.58x** | 28.8 KiB | 1,347.9 KiB | 1 / 1 | yes |
| `corpus/05_styled_svg_report.html` | 2.93 | 51.23 | **17.48x** | 24.0 KiB | 1,999.3 KiB | 1 / 1 | yes |
| `templates/invoice-factur-x.html` | 7.18 | 203.70 | **28.37x** | 48.0 KiB | 4,142.3 KiB | 1 / 1 | yes |
| `templates/multipage-report.html` | 20.14 | 513.27 | **25.49x** | 75.7 KiB | 10,226.2 KiB | 6 / 6 | yes |
| `templates/resume.html` | 7.81 | 232.90 | **29.82x** | 40.0 KiB | 3,260.1 KiB | 1 / 1 | yes |
| `templates/rtl-i18n-document.html` | 16.67 | 139.33 | **8.36x** | 62.7 KiB | 19,787.4 KiB | 1 / 1 | yes |

### Targeted Stress Suite (`benchmarks/stress/`)

| Stress Fixture | Pagedom (ms) | WeasyPrint (ms) | Speedup | Pagedom Py Heap* | WeasyPrint Py Heap* | Pages (P / W) | Pagedom Deterministic |
| :--- | ---: | ---: | ---: | ---: | ---: | :---: | :---: |
| `stress/01_utility_css.html` (1,700+ utility rules, 4,179 nodes, `@property`) | 78.16 | 2,913.78 | **37.28x** | 194.9 KiB | 42,577.3 KiB | 18 / 18 | yes |
| `stress/02_large_table.html` (600×10 table, repeating headers/links) | 102.60 | 9,128.21 | **88.97x** | 612.3 KiB | 163,988.6 KiB | 23 / 21 | yes |
| `stress/03_repeated_images_tiled.html` (20 pages, shared logo + tiled bg) | 38.75 | 807.05 | **20.83x** | 168.8 KiB | 8,398.1 KiB | 20 / 20 | yes |
| `stress/04_svg_fontface_report.html` (20 inline SVGs + `@font-face`) | 100.76 | 560.40 | **5.56x** | 189.7 KiB | 11,742.0 KiB | 6 / 6 | yes |

\* *`tracemalloc` measures CPython-managed heap allocations. Pagedom performs DOM parsing, layout, shaping, and PDF emission inside Rust with the GIL detached, keeping Python heap pressure near the size of the returned `bytes` buffer and eliminating CPython GC pauses in worker processes. For native stage-level timings and full process Peak RSS breakdowns (`v0.8.0` → `v0.9.0`), see [`docs/perf-plan.md`](perf-plan.md).*

### Batch Invoice Throughput (40 × `templates/invoice-factur-x.html`)

| Pipeline | Total Time | Throughput | Speedup |
| :--- | ---: | ---: | ---: |
| **Pagedom `Engine.render_batch()` (Rayon, 4 vCPUs)** | **107.18 ms** | **373.2 docs/sec** | **78.64x** |
| WeasyPrint sequential Python loop | 8,428.29 ms | 4.7 docs/sec | 1.00x |

### Reproduce on Your Own Hardware

```bash
# 1. Build the local release PyO3 wheel (or `pip install pagedom`)
uvx maturin build --release --out target/wheels

# 2. Run the head-to-head WeasyPrint vs. Pagedom benchmark suite (corpus + templates + batch)
uv run --no-project --with weasyprint --with target/wheels/pagedom-*.whl \
  python benchmarks/weasyprint_compare.py --runs 3 --large-runs 1 --batch-size 40 \
  --json benchmarks/out/weasyprint_compare.json

# 3. Optional: run the targeted stress suite head-to-head
uv run --no-project --with weasyprint --with target/wheels/pagedom-*.whl \
  python benchmarks/weasyprint_compare.py --suite stress --runs 3 --large-runs 1 --batch-size 0 \
  --json benchmarks/out/weasyprint_stress.json

# 4. Optional: generate side-by-side 3-up visual diff sheets (Pagedom | WeasyPrint | 4x Diff)
cargo build --release -p pagedom-cli
uv run --with weasyprint --with pypdfium2 --with pillow \
  python benchmarks/bench.py --engine both --suite all --visual-diff --max-pages 3
```

You can also trigger the manual Linux benchmark workflow ([`.github/workflows/benchmark.yml`](../.github/workflows/benchmark.yml)) via `gh workflow run benchmark.yml` to reproduce these exact numbers on `ubuntu-latest`.

---

## 5. Recommended Cutover Checklist

1. **Swap the import in a staging branch:** Replace `from weasyprint import HTML, CSS` with `from pagedom import HTML, CSS`.
2. **Audit external URLs:** Verify that any remote `https://` logos, stylesheets, or web fonts are moved to `base_url` local directories, `data:` URIs, or pre-fetched stylesheets.
3. **Run visual diffs on critical templates:** Use `benchmarks/bench.py --engine both --visual-diff` to inspect side-by-side PNG comparisons at 150 DPI.
4. **Lock in golden & determinism checks in CI:** Run `benchmarks/bench.py --engine pagedom --check-determinism --save-golden` and verify `--check-golden` on every template PR.
5. **Strip native OS graphics packages from your Dockerfile:** Remove `libpango-1.0-0`, `libpangocairo-1.0-0`, `libgdk-pixbuf-2.0-0`, `libcairo2`, and `libffi-dev`, leaving only the minimal fonts you actually use.
