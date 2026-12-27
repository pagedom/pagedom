# Pagedom — Feature Roadmap (WeasyPrint Parity & Beyond)

A living, version-independent feature plan tracking two phases:
1. **Phase A (Steps F1–F4):** Closing all remaining CSS, layout, PDF, and binding gaps compared to WeasyPrint.
2. **Phase B (Steps F5–F8):** Exceeding WeasyPrint with pure-Rust capabilities targeting PrinceXML / Antenna House / modern-web-to-PDF parity.

Companion plans:
- [refactor-plan.md](refactor-plan.md) — Security hardening, bug fixes, DRY consolidation & module decomposition.
- [perf-plan.md](perf-plan.md) — Benchmark-driven speed & memory optimizations.

## Global Invariants (Enforce on Every Step)

- `#![forbid(unsafe_code)]` across all 7 workspace crates; zero C/browser dependencies.
- Byte-for-byte deterministic PDF output across `x86_64` and `wasm32`.
- Explicit untrusted-input budgets (`max_dom_nodes`, `max_pages`, `max_nesting_depth`) and offline-by-default SSRF safety.
- Zero warnings under `cargo test --offline`, `cargo clippy --workspace --all-targets`, `cargo fmt --check`, and `wasm32-unknown-unknown` builds.
- Update [weasyprint-migration.md](weasyprint-migration.md) and `CHANGELOG.md` as each step lands.

## Progress Tracker

### Phase A — Close Remaining Gaps vs. WeasyPrint
- [ ] **Step F1:** CSS shorthands, `@media` queries, `::marker`, `quotes`, `border-image` & visual parity
- [ ] **Step F2:** Typography completeness (`font-synthesis`, `writing-mode`, `<ruby>`, `text-emphasis`, `target-counters`)
- [ ] **Step F3:** Layout, tables, floats & `@page` parity (`inline-block`, `vertical-align`, `margin-break`, `@page :nth()`)
- [ ] **Step F4:** Interactive PDF AcroForms, PDF encryption/permissions, PDF/X, viewer preferences & binding parity

### Phase B — Exceed WeasyPrint
- [ ] **Step F5:** Commercial pre-press (Spot colors, Overprint, CMYK ICC profiles), PDF/UA-2 & Knuth-Plass typography
- [ ] **Step F6:** Next-gen CSS layout & graphics (`subgrid`, `mask-image`, `shape-outside`, `anchor-positioning` / sidenotes, true `blur()`)
- [ ] **Step F7:** Native vector MathML Core, built-in vector Barcodes/QR codes & PAdES digital signature hooks
- [ ] **Step F8:** Layout debug overlay (`--debug-boxes`), streaming large-ledger pipeline & C/N-API ecosystem

---

## Phase A — Close Remaining Gaps vs. WeasyPrint

### Step F1: CSS Shorthands, `@media` Evaluation, `::marker`, `quotes` & Visual Parity
**Goal:** Close the most common CSS syntax and visual gaps hit when migrating real-world WeasyPrint/web templates.

- **Scope:**
  - [ ] **`font` shorthand & font descriptors:** Implement the full CSS `font` shorthand (`[style variant weight stretch] size [/line-height] family`), `font-stretch`/`font-width`, `font-kerning`, and `font-variant` (`small-caps`, `all-small-caps`, `ligatures`, `caps`, `east-asian`).
  - [ ] **CSS core properties:** `all: initial | inherit | unset | revert`, `counter-set`, `quotes` + `open-quote` / `close-quote` / `no-open-quote` / `no-close-quote` inside `content:`, and `::marker` pseudo-element styling (`color`, `font-*`, `content`).
  - [ ] **Full `@media` & `@import` query evaluation:** Evaluate media features (`width`, `height`, `min-*`, `max-*`, `orientation`, `aspect-ratio`, `prefers-color-scheme`, `resolution`, `monochrome`/`color`) with `and`/`or`/`not` combinators against the active page geometry; support `@import "x.css" layer(...) supports(...) <media-query>;`.
  - [ ] **Borders & backgrounds parity:** Elliptical `border-radius` (`horizontal / vertical` radii), 3D border styles (`groove`, `ridge`, `inset`, `outset`), `border-image` (`source`, `slice`, `width`, `outset`, `repeat`), `background-blend-mode`, and `isolation: isolate`.
- **Acceptance Criteria:**
  - End-to-end tests verify `font:` shorthands, `::marker`, nested `quotes`, responsive `@media (min-width: ...)` print rules, elliptical `border-radius`, and `border-image` deterministically.

---

### Step F2: Typography Completeness & International Typesetting
**Goal:** Eliminate font-face fallback surprises and add full vertical / East Asian / editorial typography support.

- **Scope:**
  - [ ] **Faux bold & italic (`font-synthesis`):** Implement `font-synthesis-weight` / `font-synthesis-style` oblique skew (`transform`) and stroke-emboldened fallback when a registered font family lacks true bold/italic faces (major practical gap vs. Pango/WeasyPrint).
  - [ ] **Vertical writing modes:** Implement `writing-mode` (`horizontal-tb | vertical-rl | vertical-lr`), `text-orientation` (`mixed | upright | sideways`), and `text-combine-upright` (tate-chu-yoko) with logical property mapping.
  - [ ] **East Asian & editorial inline typography:** `<ruby>` / `<rt>` / `<rp>` ruby annotations, `text-emphasis` (`style`, `color`, `position`), `line-break` (`auto | loose | normal | strict | anywhere`), `text-justify`, and `text-decoration-skip-ink`.
  - [ ] **GCPM & image polish:** Complete `target-counters(attr(href), counter, separator, style)` (honoring `separator`), `string-set` `first-except` policy, `content: attr(name, fallback)`, `image-resolution`, `image-rendering` (`pixelated`/`crisp-edges` → PDF `/Interpolate false`), and `list-style-image` sizing/alignment.
- **Acceptance Criteria:**
  - Single-weight webfont with `<b>`/`<em>` renders visually bold/italic via `font-synthesis`; Japanese vertical text + `<ruby>` + `text-emphasis` renders deterministically under `PDF/UA-1`.

---

### Step F3: Layout, Tables, Floats & `@page` Paged Media Parity
**Goal:** Close remaining box-model, table, multi-column, and CSS Paged Media L3 / GCPM layout gaps vs. WeasyPrint.

- **Scope:**
  - [ ] **Inline & form-box layout:** Full `display: inline-block` shrink-to-fit & pagination, full `vertical-align` (`baseline`, `sub`, `super`, `text-top`, `text-bottom`, `middle`, `top`, `bottom`, `<length>`, `<percentage>`), `display: inline-table`, `<fieldset>`/`<legend>` border-notch rendering, `<details>`/`<summary>`, and `caption-side: bottom`.
  - [ ] **Table & multicol fragmentation:** `break-before`/`break-after`/`break-inside: avoid` on `<tr>`/`<tbody>`/`<thead>`, `visibility: collapse` on table rows/columns, floats and footnotes inside `multicol` containers, `column-span: all` inside nested blocks, and `margin-break` (`auto | keep | discard`) / `margin-trim`.
  - [ ] **CSS Paged Media L3 & GCPM:** `@page :nth(An+B)` selectors, named page groups (`page: ...` resetting `:first` per page group), `footnote-display` (`block | inline | compact`), `footnote-policy` (`auto | line | block`), and multi-page `@page` margin-box width/height negotiation edge cases.
- **Acceptance Criteria:**
  - Expanded WPT Paged Media suite covers `@page :nth()`, `margin-break`, `inline-block` + `vertical-align`, `<tr>` `break-inside: avoid`, `caption-side: bottom`, and footnotes inside `multicol`.

---

### Step F4: Interactive AcroForms, PDF Encryption, PDF/X & Binding Parity
**Goal:** Close the remaining PDF-format and Python/WASM/CLI API gaps vs. WeasyPrint.

- **Scope:**
  - [ ] **Interactive PDF AcroForms (opt-in `pdf_forms: bool`):** Emit native PDF `/AcroForm` interactive widgets for `<input type="text|checkbox|radio|password|submit">`, `<textarea>`, and `<select>` while keeping crisp static print rendering as default; support CSS `appearance: none`.
  - [ ] **PDF Security & Encryption:** Optional user/owner password protection, AES-256 encryption, and granular permission flags (print, copy, modify, annotate, fill forms).
  - [ ] **Commercial print & viewer metadata:** `PDF/X-1a` & `PDF/X-4` conformance profiles (where supported by `krilla`), `/ViewerPreferences` (`PageMode`, `PageLayout`, `FitWindow`, `CenterWindow`, `HideToolbar`, initial zoom/destination), deterministic custom PDF `/ID`, and custom document properties.
  - [ ] **Full Rust / Python / WASM / CLI API parity:**
    - Python: `Engine(system_fonts=False)`, `xmp_metadata`, `default_page`, `authors`/`keywords`/`creator`/`text_direction`, `Engine.register_resource()`, `Engine.merge_htmls()`, `HTML(url=...)` via opt-in `url_fetcher`, and `RenderOutput` / lightweight diagnostics API.
    - WASM: `setXmpMetadata`, `authors`/`keywords`/`creator`/`text_direction`, `WasmDocument` metadata/bookmarks/bounds, and richer `raw-abi` options.
    - CLI: multi-file / directory batch rendering via `Engine::render_batch`.
- **Acceptance Criteria:**
  - WeasyPrint migration guide reaches full parity across every table row (including interactive forms, encryption, and PDF/X).

---

## Phase B — Exceed WeasyPrint

### Step F5: Commercial Pre-Press, PDF/UA-2 & Optimal Book Typography
**Goal:** Surpass WeasyPrint and rival commercial engines (PrinceXML / Antenna House) for books, publishing, and offset print.

- **Scope:**
  - [ ] **Spot colors & overprint:** `@color-profile` + `color(--pantone-185 1)` mapped to PDF `/Separation` / `/DeviceN` color spaces with alternate CMYK/sRGB tint transforms, CMYK overprint graphics state (`OP`/`op`/`OPM`), and custom CMYK ICC `OutputIntent` embedding.
  - [ ] **Knuth-Plass optimal paragraph line breaking:** Wire `text-wrap: pretty` to a pure-Rust optimal total-badness dynamic-programming line breaker (minimizing raggedness, river/hyphenation penalties, and widow lines — higher typographic quality than greedy Chrome/WeasyPrint).
  - [ ] **Editorial polish:** CSS `initial-letter` (multi-line drop caps), `hanging-punctuation` / optical margin alignment, and `PDF/UA-2` (ISO 14289-2 / PDF 2.0 accessibility) + structured JSON/HTML accessibility & conformance preflight report.
- **Acceptance Criteria:**
  - Book-typography showcase demonstrates Knuth-Plass vs. greedy breaking, drop caps, hanging punctuation, and spot-color/overprint PDF streams.

---

### Step F6: Next-Gen CSS Layout & Graphics Beyond WeasyPrint
**Goal:** Support modern CSS layout and graphic primitives that neither WeasyPrint nor legacy print engines handle.

- **Scope:**
  - [ ] **CSS `subgrid`:** `grid-template-columns: subgrid` / `grid-template-rows: subgrid` via `taffy` so nested cards align across parent grid tracks.
  - [ ] **CSS Masking & true blur filters:** `mask-image` / `mask-mode` / `mask-size` / `mask-position` / `mask-repeat` backed by native PDF soft masks (`/SMask`), plus opt-in pure-Rust offscreen rasterization for `filter: blur(...)` and `backdrop-filter` (with configurable DPI).
  - [ ] **CSS Shapes & Marginalia:** `shape-outside` (`circle()`, `ellipse()`, `polygon()`, `inset()`) for wrapping text around non-rectangular floats, plus Tufte-style marginalia (`float: sidenote` / CSS `anchor-positioning` `anchor-name` & `anchor()`).
  - [ ] **Full UAX #14 / CJK Kinsoku & loadable hyphenation packs:** Strict Japanese/Chinese line-break rules (JIS X 4051) and feature-gated / runtime-loadable TeX hyphenation dictionaries for 30+ languages.
- **Acceptance Criteria:**
  - Showcase templates verify `subgrid`, `/SMask` masking, `shape-outside` text wrap, and sidenotes deterministically across `x86_64` and `wasm32`.

---

### Step F7: Native Vector MathML, Barcodes/QR & Digital Signatures
**Goal:** Eliminate external JS/image pre-rendering pipelines for scientific, financial, logistics, and legal PDFs.

- **Scope:**
  - [ ] **Pure-Rust MathML Core (`<math>`):** Layout and crisp vector PDF rendering for `<mfrac>`, `<msqrt>`, `<mroot>`, `<msup>`, `<msub>`, `<msubsup>`, `<munder>`, `<mover>`, `<mtable>` matrices, and stretchy delimiters using OpenType `MATH` tables.
  - [ ] **Native vector Barcodes & QR codes:** Pure-Rust vector emission for QR Code, Swiss QR-Bill, DataMatrix, Code128, and EAN-13 (via custom element or helper / inline SVG generation) with razor-sharp PDF vector paths and PDF/UA `alt` text.
  - [ ] **PAdES Digital Signature Hooks:** Pure-Rust PDF `/Sig` placeholder allocation, byte-range digest calculation, and pluggable signing callback so callers can sign Factur-X invoices and legal contracts without re-parsing the PDF.
- **Acceptance Criteria:**
  - Scientific paper with MathML, Swiss QR-Bill invoice with vector QR + Factur-X, and signed PDF tests pass byte-for-byte deterministically.

---

### Step F8: Visual Debugging, Streaming Scale & Multi-Runtime Ecosystem
**Goal:** Make Pagedom the easiest HTML-to-PDF engine to debug, scale, and embed in any language.

- **Scope:**
  - [ ] **Visual layout debug overlay (`--debug-boxes` / `RenderOptions::debug_overlay`):** Optional translucent guides for `@page` margins, margin boxes, block/flex/grid tracks, baselines, floats, and overflow highlights drawn directly onto output pages.
  - [ ] **Streaming / chunked large-ledger mode:** Bounded-memory incremental page emission or chunked document assembly targeting 10,000+ page financial ledgers without holding every page's display list in RAM simultaneously.
  - [ ] **Multi-runtime bindings:**
    - C ABI (`pagedom-c` with generated `pagedom.h`) enabling first-class Go, .NET, Java, Ruby, and PHP wrappers.
    - Native Node.js N-API package (`@pagedom/node`) alongside zero-config Cloudflare Workers / Deno / Bun WASM packages.
    - Playground upgrades: interactive box-inspector, live diagnostics panel, and embedded SVG flamegraph viewer.
- **Acceptance Criteria:**
  - 10,000-page ledger benchmark runs within bounded RSS; `--debug-boxes` visually highlights layout regions without altering normal render output.
