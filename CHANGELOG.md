# Changelog

All notable changes to Pagedom (formerly Charta) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Performance
- **`ComputedStyle` Slimming & `Arc<ComputedStyle>` Sharing (`pagedom-css`, `pagedom-layout`, `docs/perf-plan.md` Step P2):**
  - Factored rare/domain-specific properties out of `ComputedStyle` behind `Option<Box<_>>` (`SizingStyle`, `BackgroundStyle`, `EffectsStyle`, `PositionStyle`, `FlexStyle`, `GridStyle`, `MulticolStyle`, `CmykStyle`, `PagedStyle`) and `Option<Arc<InheritedRareStyle>>` (including `Option<Arc<SvgStyle>>`), and packed `margin_*_auto` × 4 and `dir_auto` into a 1-byte `StyleFlags`, shrinking `size_of::<ComputedStyle>()` from ~1.8 KB down to **328 bytes** (`<= 384` unit-test budget) while keeping hot box-model fields inline.
  - Eliminated double-construction in `resolve_styles_inner`, stored `Arc<ComputedStyle>` across `StyleTree` (sharing parent `Arc<ComputedStyle>` directly for `NodeData::Text` and non-element nodes with zero allocation, plus O(1) `Arc::clone` inheritance for `InheritedRareStyle`), and skipped allocating rare sub-structs when assigning default values onto `None` slots.
  - Shared `Arc<ComputedStyle>` across `pagedom-layout` (`BlockNode`, `BlockChild::Inline`, `ListMarker::Text`, `InlineItem::*`, `TableNode`/`TableSection`/`TableRow`/`TableCell`, `FlexGridNode`, `ReplacedNode`, `DeferredInlineBlock`, `FootnoteItem`, `Paginator`), using `Arc::make_mut` only for rare mutated elements (`<hr>`, `<fieldset>`, `<legend>`, form widgets, HTML `width` attr overrides).
  - Benchmark deltas (vs Step P1, `--runs 10 --profile`): `02_financial_report.html` (36,449 nodes) Peak RSS `283.9 -> 152.8 MiB` (**-46.2%**) and CSS cascade `44.18 -> 21.74 ms` (**2.03× faster**); `02_large_table.html` (15,079 nodes) Peak RSS `149.3 -> 88.7 MiB` (**-40.6%**), CSS cascade `20.46 -> 9.40 ms` (**2.18× faster**), warm total `154.96 -> 126.39 ms` (**-18.4%**); `01_utility_css.html` Peak RSS `41.0 -> 32.1 MiB` (**-21.7%**) and CSS cascade `5.38 -> 3.32 ms` (**1.62× faster**), with 100% byte-for-byte identical SHA-256 PDF output across all 13 corpus, stress, and template documents (Standard & `PDF/UA-1`).
- **CSS Cascade Indexing, `@property` Fast Path & `OwnedOrRef` Boxing (`pagedom-css`, `docs/perf-plan.md` Step P1):**
  - Added `by_id` and `by_class` buckets to `BucketSet` / `RuleIndex` (keyed `#id` > first `.class` > `tag` > universal) and replaced linear rule-match deduplication with sort-and-coalesce in `collect_sheet`.
  - Fixed the `@property` fast path in `apply_declarations_with_registry` to reuse `inherit_vars_with_registry` with `Arc::ptr_eq` sharing when `!has_custom`, eliminating per-element custom-property `HashMap` clones.
  - Boxed large `Property` shorthand/geometry variants and `OwnedOrRef::Owned(Box<Property>)` (shrinking `OwnedOrRef` to 16 bytes), added Pass 0 presence flags to skip unused Pass 1a/1b declaration scans, skipped `DomIndex::build` when no structural pseudo-classes or `+`/`~` combinators exist, parallelized pseudo-element matching with Rayon, cached `RuleIndex`/`DomIndex` across `@container` re-resolution passes, and removed hot-path `String`/`Vec` allocations across `parse_property`, `DomIndex::build`, `[attr*=val i]`, `vars.rs`, and `counter_style.rs`.
  - Benchmark delta (`01_utility_css.html`, 1,700+ utility rules, 4,179 DOM nodes, active `@property`): CSS cascade `57.35 ms -> 5.38 ms` (**10.66× faster**, `-90.6%`), CSS parse `5.25 ms -> 2.29 ms` (**2.29× faster**), warm total `263.83 ms -> 100.06 ms`, with 100% byte-for-byte identical SHA-256 PDF output across all 13 corpus, stress, and template documents (Standard & `PDF/UA-1`).

### Added
- **Performance Baseline & Targeted Stress Benchmark Suite (`docs/perf-plan.md` Step P0):**
  - Added deterministic stress-fixture generator (`benchmarks/stress/generate.py`) producing 4 targeted HTML/CSS/SVG/`@font-face` stress fixtures (utility-CSS heavy with `@property`, 600×10 paginated table with repeating headers/links, 20-page repeated-image & tiled-background report, and 20-SVG custom `@font-face` report).
  - Extended `benchmarks/bench.py` with `--suite stress` and `--profile` stage-timing (`dom`, `css_parse`, `css_cascade`, `layout`, `paint`, `pdf`) + cross-platform child Peak RSS capture.
  - Added P6 micro-benchmarks `crates/pagedom/examples/perf_overlay.rs` (50-page `Document::overlay` watermark) and `crates/pagedom-wasm/examples/perf_wasm.rs` (50 repeated `CoreWasmEngine` renders with 5 MiB registered resources), and recorded full `v0.8.0` baselines in `docs/perf-plan.md`.

## [0.8.0] - 2026-12-27

### Added
- **CSS `@property` (CSS Properties & Values API Level 1) (`pagedom-css`):**
  - Added `PropertySyntax`, `SyntaxComponent`, `SyntaxMultiplier`, `PropertyRule`, `RegisteredProperty`, and deterministic `BTreeMap`-backed `PropertyRegistry` (`StyleTree::properties()`), parsing `@property --<name> { syntax; inherits; initial-value; }` at top level and inside `@media print`, `@supports`, and `@layer` blocks.
  - Enforced computational-independence checks (`var()`, relative font/viewport units, `currentColor`, `light-dark()` rejected in `initial-value`), `|` alternations, `+`/`#` list multipliers, percentage-free `<length>` vs. `<length-percentage>` `calc()` validation, and zero-overhead fast paths when no `@property` rules are declared.
  - Wired `inherits: false` reset-to-initial-value semantics, CSS-wide keywords (`initial`, `inherit`, `unset`, `revert`), and memoized DFS same-element dependency & cycle resolution across elements, pseudo-elements, `@container`, `@page`, `@footnote`, `@page` margin boxes, and inline `<svg>`.
- **CSS Color Level 5 (`from <color>` Relative Colors, `light-dark()` & `color-scheme`) (`pagedom-css`):**
  - Added inherited `color-scheme` (`normal | [light | dark]+ && only?`, defaulting to `Light` for print) and `light-dark(<color>, <color>)` deferred color resolution across all color properties.
  - Implemented relative color syntax (`from <color>`) for all 7 color spaces (`rgb`/`rgba`, `hsl`/`hsla`, `hwb`, `oklab`, `oklch`, `lab`, `lch`) with channel keywords, `none`, `calc()`/`min()`/`max()`/`clamp()` channel math (depth-capped at 32), origin alpha preservation, eager folding for concrete operands, and deferred `currentColor` / `light-dark()` / `color-mix()` evaluation in cascade.
- **Individual Transform Properties (`translate`, `scale`, `rotate`) (`pagedom-css`, `pagedom-layout`):**
  - Added CSS Transforms Level 2 `translate`, `scale`, and `rotate` parsing/cascade (including 3D syntax compatibility), `ComputedStyle::{has_transform, effective_transform_ops, effective_transform_matrix}` composing in exact spec order (`translate → rotate → scale → transform`), and stacking-context integration.
- **Vector/PDF-Native CSS `filter` Subset (`pagedom-css`, `pagedom-layout`, `pagedom-paint`):**
  - Added `filter: none | <filter-function>+` (`opacity()`, `grayscale()`, `sepia()`, `brightness()`, `contrast()`, `invert()`, `saturate()`, `hue-rotate()`, `drop-shadow()`) with W3C 5×4 sRGB `ColorMatrix` composition, stacking-context creation, `PushFilter`/`PopFilter` display-list color transformation (suppressing `DeviceCMYK` overrides inside filtered scopes), opacity composition, and PDF/UA-1 artifact-tagged vector `drop-shadow()` across blocks, Flex/Grid/Tables, and replaced `<img>`/`<svg>` elements.
- **Box Alignment `place-*` Shorthands, `text-wrap: balance` / `nowrap` & `@supports` (`pagedom-css`, `pagedom-layout`):**
  - Added `place-items`, `place-content`, and `place-self` 1- and 2-value shorthands (`baseline` supported), inherited `text-wrap` / `text-wrap-mode` / `text-wrap-style` (`wrap`, `nowrap`, `balance`, `pretty`, `stable`), deterministic 12-iteration binary-search `text-wrap: balance` line-width balancing for 2–6 line blocks, and `@supports` registration for all 11 new `v0.8.0` properties.
- **End-to-End Integration & Determinism Suite (`crates/pagedom/tests/v08_features.rs`):**
  - Added 13 end-to-end and regression tests covering all 5 pillars plus a combined Tailwind v4 showcase verified byte-for-byte deterministic under `Standard`, `PDF/UA-1`, and `PDF/A-3a+UA-1`.

## [0.7.0] - 2026-12-26

### Added
- **Selectors Level 4 (`:has()`, Full Attribute Operators & `@supports selector()`) (`pagedom-css`):**
  - Implemented `:has(<relative-selector-list>)` supporting implicit descendant, child (`>`), next-sibling (`+`), subsequent-sibling (`~`), and chained relative selectors with exact W3C specificity, `DomIndex`-accelerated traversal, visited-state cycle guards, and nested-`:has()` / pseudo-element rejection.
  - Added all Selectors Level 4 attribute operators (`=`, `~=`, `|=`, `^=`, `$=`, `*=`) with `i` / `s` case-sensitivity modifiers and `@supports selector(<selector>)` evaluation.
- **CSS Container Queries (`@container`, `container-type`, `container-name`, `container`) (`pagedom-css`, `pagedom-layout`):**
  - Added `container-type: normal | inline-size | size`, `container-name`, `container` shorthand, and `@container [<name>] (<condition>)` (top-level and nested inside selectors/layers) supporting `width`, `inline-size`, `height`, `block-size`, `min-*`/`max-*`, `aspect-ratio`, `orientation`, range syntax (`>=`, `<=`, `>`, `<`, `=`, double-bounded `200pt <= width <= 400pt`), and `and`/`or`/`not`.
  - Wired zero-overhead-when-unused layout-integrated container measurement into `pagedom-layout` (resolving containers inside CSS Grid, Flexbox, tables, and blocks with up to 4 fixed-point convergence passes for nested containers).
- **CSS Grid `grid-template-areas` / `grid-area` & Full Logical Properties Level 1 (`pagedom-css`, `pagedom-layout`):**
  - Added `grid-template-areas` (including `.`/`...` null cells and CSS Grid L1 §7.3 rectangular validation) and `grid-area` (named areas and 1–4 `/`-separated line shorthands) wired into `taffy` grid placement.
  - Added direction-aware logical dimensions (`inline-size`, `block-size`, `min/max-inline-size`, `min/max-block-size`), `margin-inline`/`margin-block`, `padding-inline`/`padding-block`, `inset-inline`/`inset-block` (and `-start`/`-end`), `border-inline`/`border-block` (shorthands + `-width`/`-style`/`-color` longhands), and logical corner radii (`border-start-start-radius`..`border-end-end-radius`).
- **Inline `<svg>` CSS Integration & Offline Asset Loading (`pagedom-css`, `pagedom-layout`):**
  - Propagated computed CSS `color` (`currentColor`), `font-size`, `font-family`, and `var(--*)` custom properties into inline `<svg>` attributes, inline `style="..."`, and embedded `<style>` blocks, and added CSS `fill`, `stroke`, `stroke-width`, `fill-opacity`, and `stroke-opacity` cascading onto SVG elements.
  - Resolved inline `<svg><image href="...">` / `xlink:href="..."` assets through `ResourceLoader` / `base_dir` into safe embedded `data:` URIs while blocking remote URLs with `BlockedRemoteResource` diagnostics.
- **Visual & Table Polish (`empty-cells`, `line-clamp`, `background-origin`) (`pagedom-css`, `pagedom-layout`, `pagedom-paint`):**
  - Added inherited `empty-cells: show | hide` for `border-collapse: separate` tables, `line-clamp` / `-webkit-line-clamp` (plus `display: -webkit-box` block fallback) with automatic trailing ellipsis, and `background-origin: border-box | padding-box | content-box` positioning gradients and background images independently of `background-clip`.
- **End-to-End Integration & Determinism Suite (`crates/pagedom/tests/v07_features.rs`):**
  - Added 6 end-to-end tests covering `:has()` / attribute operators / `@supports selector()`, Grid + nested `@container` queries, `grid-template-areas` + LTR/RTL logical properties, inline `<svg>` CSS & virtual `<image>` loading, `empty-cells: hide` / `-webkit-line-clamp: 2` / `background-origin: content-box`, and a combined Tailwind-style dashboard rendered deterministically under `PDF/UA-1` and `PDF/A-3a+UA-1`.

### Fixed
- **Flex/Grid Nested Bookmarks & Anchors (`pagedom-layout`):** Recorded `<h1>`–`<h6>` PDF `/Outlines` bookmarks and `#id` anchors inside unsplit Flex/Grid containers and bands so Grid/Flex headers satisfy strict `PDF/UA-1` outline validation.
- **Python `pdf_standard` Error Message (`pagedom-py`):** Listed `pdf/a-2a+ua-1` and `pdf/a-3a+ua-1` in `parse_pdf_standard`'s invalid-value error message.

## [0.6.0] - 2026-12-26

### Added
- **PDF Image & SVG Deduplication Cache + `@font-face` SVG Family Aliases (`pagedom-pdf-backend`, `pagedom-layout`, `pagedom`):**
  - Added deterministic per-document content-addressed caches inside PDF emission (`ImageCacheKey` with 128-bit FNV-1a and `interpolate_images` isolation for PDF/A conformance; `SvgCacheKey` caching parsed `Arc<usvg::Tree>`), reusing PDF Image XObjects across repeated logos, icons, backgrounds, and overlays.
  - Preserved `@font-face` and `Engine::register_font_with_family` CSS family aliases (`custom_font_aliases` / `PdfDocumentMetadata.svg_font_aliases`, deduplicated across `Document::merge` and `Document::overlay`) and added pure-Rust SVG `font-family` attribute / `<style>` / inline `style="..."` alias resolution so inline `<svg><text>` resolves aliased web fonts deterministically without host system fonts.
- **`display: contents`, Shrink-to-Fit `inline-flex`/`inline-grid`, & Flex/Grid Fragmentation Hardening (`pagedom-css`, `pagedom-layout`):**
  - Added `Display::Contents` unwrapping across block, inline (preserving `<a>` links, anchors, `string-set`, counters, and `::before`/`::after`), flex/grid, and table containers (`<table>`, `<tbody>`, `<tr>`), while suppressing replaced `<img>`/`<svg>` boxes per CSS Display 3.
  - Added shrink-to-fit `width: auto` sizing for `display: inline-flex` and `display: inline-grid` via cached intrinsic width measurement.
  - Hardened `layout_flex_grid_paginated` to honor direct children's `break-before`, `break-after`, named `page` switches (truncating stale leading gaps on fresh pages), `break-inside: avoid` vs. tall splittable band fragmentation with font-metric start heights, and `box-decoration-break: clone`.
- **CSS Counter Styles Level 3 (`@counter-style` & Predefined International Styles) (`pagedom-css`, `pagedom-layout`, `pagedom-pdf-backend`):**
  - Implemented `@counter-style` parsing (including inside `@media print`, `@supports`, and `@layer`) and a `BTreeMap`-backed `CounterStyleRegistry` supporting all 7 systems (`cyclic`, `numeric`, `alphabetic`, `symbolic`, `additive`, `fixed`, `extends`), `negative`, `prefix`, `suffix`, `range`, `pad`, `fallback`, `@layer` precedence, forbidden-name guards, and cycle-safe resolution.
  - Added built-in W3C counter styles (`lower-greek`, `cjk-decimal`, `hiragana`, `katakana`, `arabic-indic`, `persian`, `hebrew`, `armenian`, `georgian`, `disc`, `circle`, `square`, `disclosure-open`, `disclosure-closed`) and wired custom/overridden counter styles across `list-style-type`, `counter()`, `counters()`, `target-counter()`, footnotes, and `@page` margin boxes with safe PDF `/PageLabels` fallback.
- **Print Typography Polish (`pagedom-css`, `pagedom-layout`):**
  - Added inherited `text-align-last` (`auto | start | end | left | right | center | justify`, including multi-line/multi-span last-line justification, forced-break lines, `text-indent`, and RTL `start`/`end`), `text-underline-offset` (`auto | <length> | <percentage>`), and `tab-size` (`<number> | <length>` with multi-span column continuity across `<pre>` runs).
- **End-to-End Integration & Determinism Suite (`crates/pagedom/tests/v06_features.rs`):**
  - Added 11 end-to-end integration tests covering 15-page PNG XObject deduplication, repeated SVG & `@font-face` SVG alias rendering without system fonts under PDF/UA-1, `display: contents` layout geometry, shrink-to-fit `inline-flex`/`inline-grid`, Flex/Grid child breaks and `box-decoration-break: clone`, `@counter-style` / `counters()` / `target-counter()`, `text-align-last: justify` (single-line and wrapped multi-span), `text-underline-offset`, multi-span `tab-size`, and combined `PDF/UA-1` + `PDF/A-3a+UA-1` determinism.

## [0.5.0] - 2026-12-26

### Added
- **Structured Diagnostics & Preflight Warnings API (`pagedom-layout`, `pagedom`, `pagedom-cli`, `pagedom-py`, `pagedom-wasm`):**
  - Added deterministic, sorted, deduplicated non-fatal diagnostics (`DiagnosticSeverity::{Info, Warning, Error}`, `DiagnosticCode::{MissingResource, BlockedRemoteResource, InvalidImage, InvalidFont, ImportCycle, MissingFontFamily, AccessibilityIssue, BoxOverflow}`, `Diagnostic`, `DiagnosticCollector`, `diagnostics_to_json`).
  - Added `RenderOutput` and `Engine::render_html_with_diagnostics`, plus `Document::diagnostics()` (preserved/remapped across `Document::slice_pages` and `Document::merge`).
  - Exposed via CLI (`--diagnostics`, `--strict-warnings`), Python (`Document.diagnostics`), and WASM (`WasmDocument.{diagnostics, diagnosticsJson}`, `PagedomEngine.lastDiagnostics`).
- **Dual Archival + Accessibility PDF Profiles & Native `/PageLabels` (`pagedom-pdf-backend`, `pagedom`, `pagedom-cli`, `pagedom-wasm`, `playground/`):**
  - Added `PdfStandard::PdfA2aUa1` (`"pdf/a-2a+ua-1"`) and `PdfStandard::PdfA3aUa1` (`"pdf/a-3a+ua-1"`) combining `krilla`'s `Archival::{A2_A, A3_A}` and `Accessibility::UA1` validators simultaneously, CLI flags `--pdf-a2a-ua1` / `--pdf-a3a-ua1`, WASM `raw-abi` codes `10`/`11`, and Playground dropdown options.
  - Propagated `display_page_number` and `page_counter_style` onto `PageFragment` / `PageDisplayList` and emitted native PDF `/PageLabels` via `PageSettings::with_page_label` when non-default counter styles or `counter-reset: page` are used.
- **CSS Values & Units Level 4, Intrinsic Sizing, `object-position` & `background-clip` (`pagedom-css`, `pagedom-layout`, `pagedom-paint`):**
  - Added `pc`, `Q`, `ch`, `ex`, `lh`, `rlh`, `vw`, `vh`, `vmin`, `vmax` units standalone and inside `calc()`/`min()`/`max()`/`clamp()`.
  - Added `min-content`, `max-content`, and `fit-content` intrinsic sizing keywords on `width`/`min-width`/`max-width`.
  - Added `object-position` (applied alongside `object-fit` for raster images and SVGs) and `background-clip: border-box | padding-box | content-box` (clipped to rounded box rects during painting).
- **Regression & WPT Fragmentation Hardening (`crates/pagedom/tests/`):**
  - Added `crates/pagedom/tests/v05_features.rs` and expanded `crates/pagedom/tests/wpt_paged_media.rs` with 10 new fragmentation edge-case tests (nested tables, footnotes + repeating `<thead>`, floats in multi-column, RTL tables & lists, `break-inside: avoid` + `box-decoration-break: clone`, mixed named pages with `counter-reset: page`, empty forced breaks, fixed header + tall `<tfoot>`, nested flex cards).

### Changed
- **Project Rename (`Charta` → `Pagedom`):** Renamed the project and unified all unscoped package identifiers to `pagedom` (`pagedom`, `pagedom-dom`, `pagedom-css`, `pagedom-layout`, `pagedom-paint`, `pagedom-pdf-backend`, `pagedom-cli`, `pagedom-py`, `pagedom-wasm`) across crates.io, PyPI (`from pagedom import HTML, CSS`), npm (`PagedomEngine`), CLI (`pagedom`), WASM Playground, and GitHub (`pagedom/pagedom`).

## [0.4.0] - 2026-12-26

### Added
- **Safe Opt-In Virtual Resource Loading (`charta-layout`, `charta-pdf`, `charta-py`, `charta-wasm`):**
  - Added `ResourceKind::{Stylesheet, Font, Image, Attachment}`, `ResourceLoader: Send + Sync`, and `MemoryResourceLoader` (exact + stripped query/fragment + `./` normalized lookup) queried before `base_dir` across `<link rel="stylesheet">`, recursive `@import` (with virtual URL cycle protection), `@font-face`, `<img>`, CSS `background-image`, `list-style-image`, and `<link rel="attachment">`, keeping Charta strictly offline by default.
  - Added Python `resources: Mapping[str, bytes | str]` (zero GIL overhead) and WeasyPrint-compatible `url_fetcher` callback (accepting `bytes`, `str`, WeasyPrint `{"string": ...}` / `{"file_obj": ...}` dicts, file-like objects, or `None`) across `HTML`, `Engine`, and module render helpers.
  - Added WASM `ChartaEngine::{registerResource, clearResources}` and `CoreWasmEngine::{register_resource, clear_resources}`.
- **Modern CSS Color 4, Visual Effects, Variable Fonts, Bookmarks & Multilingual Hyphenation (`charta-css`, `charta-layout`, `charta-paint`, `charta-pdf-backend`):**
  - Full CSS Color 4 & 5 color parsing and gamut-clamped sRGB conversion (`crates/charta-css/src/color4.rs`): `hsl()`/`hsla()`, `hwb()`, `oklab()`, `oklch()`, `lab()`, `lch()`, and `color-mix(in <space> [<hue> hue], ...)`.
  - Native PDF blend modes (`mix-blend-mode` — all 16 W3C/PDF modes wired through stacking contexts, fragment layers, display lists, and `krilla::blend::BlendMode`), vector `text-shadow` (reverse author order, artifact-tagged for PDF/UA-1, multi-pass soft halo when blurred), `font-variation-settings` (forwarded to `parley` `FontVariations`), and `-weasy-bookmark-{level,label,state}` aliases.
  - Expanded embedded pure-Rust Knuth-Liang hyphenation (`crates/charta-layout/src/hyphenation.rs`) with Spanish (`es`), Italian (`it`), Dutch (`nl`), and Portuguese (`pt`) pattern tables alongside `en`, `de`, and `fr`.
- **`Document::overlay` Watermark & Letterhead Stamping (`charta-pdf`, `charta-cli`, `charta-py`, `charta-wasm`):**
  - Added `OverlayMode::{Background, Foreground}` and `Document::overlay(&self, overlay, mode)` cycling overlay pages modulo `overlay.page_count()` (supporting 1-page stamps and 2-page recto/verso stationery), automatically retagging overlay draw commands as PDF/UA-1 artifacts (`ArtifactKind::Background` / `PaginationOther`), aligning onto prepress `trim_box` offsets, resetting CMYK state at boundaries, and deduplicating embedded SVG fonts.
  - Exposed via CLI (`--watermark-html <file>` and `--background-html <file>`, tracked in `charta watch`), Python (`Document.overlay(other, background=...)`), and WASM (`WasmDocument.overlay(other, background)`).
- **WASM Playground & Migration Guide Refresh (`playground/`, `docs/weasyprint-migration.md`):**
  - Added `PDF/A-2a`, `PDF/A-3a`, `PDF/A-4`, `PDF/A-4f`, and `PDF/A-4e` profile selectors, optional 1-based Page Range slicing (`layoutDocument` + `renderPages`), and a new `Editorial & Pre-Press Showcase` preset to the WASM Playground; added end-to-end regression suite `crates/charta/tests/v04_features.rs`.

### Performance
- **Text Shaping & Font Fallback Optimization (`crates/charta-layout`):**
  - Pre-warmed `fontique`'s default (`locale = None`) `FallbackMap` entries for common Unicode scripts (`Latn`, `Zyyy`, `Zinh`, `Hani`, `Cyrl`, `Grek`, `Arab`, `Hebr`, `Deva`, `Thai`) once per system-font `Collection`, eliminating repeated uncached Fontconfig `FcFontMatch` calls triggered by `<html lang="...">` on untracked locales, and added a single-text-item fast path in `PreparedInline::prepare_with_indent` avoiding duplicate style resolution and span pushes (100% byte-for-byte identical SHA-256 PDF output):
  - `benchmarks/corpus/02_financial_report.html` (114 pages / 2,600 rows): `2,437.32 ms -> 522.23 ms` (**4.67x faster**; `table sizing` `1,788.02 ms -> 45.64 ms`, **39.2x faster**)
  - `templates/multipage-report.html` (6 pages): `127.72 ms -> 39.76 ms` (**3.21x faster**)
  - `templates/invoice-factur-x.html` (1 page): `47.35 ms -> 15.87 ms` (**2.98x faster**)
  - `templates/resume.html` (1 page): `29.76 ms -> 13.23 ms` (**2.25x faster**)

## [0.3.0] - 2026-12-25

### Added
- **Modern CSS Selectors, Cascade & Nesting (`charta-css`):**
  - Selectors Level 4 pseudo-classes `:not(<selector-list>)`, `:is(<selector-list>)`, `:where(<selector-list>)` with exact W3C specificity (`:where()` = `(0,0,0)`, `:is()`/`:not()` = max argument specificity, forgiving lists for `:is`/`:where`, unforgiving for `:not`, nesting capped at 32); structural pseudo-classes `:only-child`, `:first-of-type`, `:last-of-type`, `:only-of-type`, `:empty`, `:nth-last-child(An+B)`, `:nth-of-type(An+B)`, `:nth-last-of-type(An+B)`; and `::first-letter` / `::first-line` pseudo-elements (`StyleTree::first_letter_style`, `StyleTree::first_line_style`).
  - `@layer` cascade layers (statement `@layer a, b;`, block `@layer name { ... }`, anonymous `@layer { ... }`, nested `@layer a.b { ... }`, post-order layer tree ranking with reversed `!important` precedence, `@page` layer ordering, and leading `@layer` in `@import`).
  - `@supports` feature queries (`(prop: value)`, `not`, `and`, `or`, nested parentheses) evaluated against Charta's supported properties, and CSS Nesting desugared during parsing with token-aware `&` substitution (depth-capped at 32).
- **Multi-Column Layout, `box-decoration-break: clone` & Form Controls (`charta-css`, `charta-layout`):**
  - CSS Multi-column Layout Level 1 (`crates/charta-layout/src/multicol.rs`): `column-count`, `column-width`, `columns` shorthand, `column-gap`, `column-rule` (width/style/color incl. CMYK), `column-span: all` segmentation, `column-fill: auto | balance` (binary-search height balancing), RTL column ordering, and cross-page fragmentation.
  - `box-decoration-break: slice | clone` repeating borders, padding, corner radii, and backgrounds cleanly on each fragmented page/column slice.
  - Static print rendering for HTML form controls (`crates/charta-layout/src/forms.rs`): `<input>` (`text`, `email`, `url`, `tel`, `search`, `number`, `date`, `time`, `password` masked with pure vector dots, `checkbox` with pure vector checkmark, `radio`, `submit`/`button`/`reset`, `range`, `hidden` omitted), `<textarea>`, `<select>` (with pure vector dropdown triangle), `<button>`, `<progress>`, `<meter>`, and `<fieldset>`/`<legend>` print defaults, plus font-coverage fallbacks for synthesized list markers and ellipses under PDF/UA-1.
- **Pure-Rust Hyphenation & Inline Typography (`charta-layout`, `charta-css`):**
  - Self-contained Knuth-Liang hyphenation engine (`crates/charta-layout/src/hyphenation.rs`, zero new dependencies, `wasm32`-compatible via `OnceLock`) with embedded English (`en`/`en-US`/`en-GB`), German (`de`), and French (`fr`) pattern tables, `HyphensMode::{None, Manual, Auto}`, `\u{00AD}`/`&shy;` handling, `strip_soft_hyphens`, and `split_at_best_hyphen`.
  - Wired `hyphens`, `font-feature-settings`, `font-variant-numeric` (`tnum`/`pnum`/`lnum`/`onum`/`frac`/`afrc`/`zero`), `word-spacing`, `text-overflow: ellipsis` (`…` with `...` fallback), and `::first-letter` / `::first-line` styling into `parley` inline shaping (`shape_inline_entries_with_pseudos`).
- **Pre-Press Print Marks, Native `DeviceCMYK`, `outline` & `clip-path` (`charta-css`, `charta-layout`, `charta-paint`, `charta-pdf-backend`):**
  - `@page { bleed: auto | <length>; marks: none | [crop || cross]; }` with `PrepressSettings`, expanded `/MediaBox`, `krilla` `with_trim_box` / `with_bleed_box`, vector crop ticks & registration crosshairs tagged as PDF/UA pagination artifacts, and shifted links/anchors/bookmarks (zero-overhead identity path when unset).
  - Native `DeviceCMYK` color emission via `device-cmyk(c m y k [/ alpha])` (`CmykColor`, `ColorSpec`, `ColorValue::Cmyk`) across page/box backgrounds, borders, outlines, column rules, and text runs in non-PDF/A documents, with automatic `cmyk.to_srgb()` fallback under PDF/A standards.
  - `outline` (`outline-width`, `outline-style`, `outline-color`, `outline-offset`, shorthand) with solid/dashed/dotted/double rounded strokes and zero layout impact; `clip-path` (`inset()`, `circle()`, `ellipse()`, `polygon()`) translated to native `krilla` `Surface::push_clip_path`.
- **Enterprise PDF Standards & Multi-Step `Document` API (`charta-pdf-backend`, `charta-pdf`, `charta-py`, `charta-wasm`):**
  - Added `PdfStandard::{PdfA2a, PdfA3a, PdfA4, PdfA4f, PdfA4e}` (mapped to `krilla 0.8.2` `Archival::{A2_A, A3_A, A4, A4F, A4E}`, including `%PDF-2.0` output and omitted `/Info` for PDF/A-4*) plus `PdfStandard::parse` / `as_str`.
  - Added multi-step `Document` & `PageInfo` API (`Engine::render_document`, `Engine::render_document_with`, `Engine::merge_htmls`, `Document::slice_pages`, `Document::to_pdf_pages`, `Document::merge`, `Document::merge_to_pdf`) with link/bookmark/anchor remapping, struct-tree merging/pruning, and attachment/font deduplication across Rust, Python (`HTML.render()`, `Document`, `Page`, `Bookmark`, `doc.copy()`, `Document.merge()`), and WASM (`WasmDocument`, `ChartaEngine::{layoutHtml, renderPages, mergeHtmls}`, `raw-abi` standard codes `0..=9`).
- **CLI Live-Reload, Page Slicing & Regression Suites (`charta-cli`, `charta-pdf`):**
  - Added pure-Rust `charta watch` mode (`charta watch <input.html>` / `--watch`) with `--css <file.css>` (repeatable), `--interval-ms <ms>` (default `300`), and `--once`, polling input/stylesheets/attachments/local assets via `std::fs::metadata` with single-line timing output and error resilience.
  - Added CLI enterprise standard flags (`--pdf-a2a`, `--pdf-a3a`, `--pdf-a4`, `--pdf-a4f`, `--pdf-a4e`, `--pdf-standard <name>`) and 1-based `--pages <spec>` page-range slicing (`1-3,5`, `2-`, `-3`).
  - Added regression suites `crates/charta/tests/wpt_paged_media.rs` (12 tests), `crates/charta/tests/enterprise_document_api.rs` (6 tests), and `crates/charta/tests/v03_features.rs` (4 tests) with embedded FIPS 180-4 SHA-256 2x determinism verification.

### Performance
- **Flex/Grid Layout Caching (`crates/charta-layout/src/taffy_layout.rs`):** Added deterministic `TaffySession` memoizing `taffy::compute_layout_with_measure` callbacks, `PreparedInline` text shaping, intrinsic widths, and allocation-free subtree heights across nested blocks/tables/flex/grids (byte-for-byte identical PDF output):
  - `templates/resume.html`: `259.54 ms -> 26.68 ms` (**9.7x faster**, `-89.7%`; `block/flex/text flow` `248.06 ms -> 18.74 ms`)
  - `benchmarks/corpus/03_resume_flex.html`: `108.19 ms -> 14.97 ms` (**7.2x faster**, `-86.2%`)
  - `templates/invoice-factur-x.html`: `92.15 ms -> 39.19 ms` (**2.4x faster**, `-57.5%`)
  - `templates/multipage-report.html`: `113.89 ms -> 112.63 ms` (`-1.1%`, zero regression)

### Fixed
- **CI macOS Runner Pool Timeouts (`.github/workflows/ci.yml`):** Updated both `rust` and `python` matrix jobs from `macos-latest` to `macos-15-intel` to match commit `cd70d9d` in `.github/workflows/release.yml`.
- **Debug Stack Frame Overflow (`crates/charta-layout/src/block.rs`):** Extracted `collect_node` branches into `#[inline(never)]` helpers so `fuzz_stress::deeply_nested_dom_respects_budget_without_stack_overflow` passes cleanly on the default 2 MB debug test stack.

## [0.2.0] - 2026-12-23

### Added
- **Ecosystem & Adoption (Milestone 14):**
  - Real-world HTML+CSS Paged Media template suite (`templates/`) covering commercial B2B invoices with Factur-X / EN 16931 XML (`invoice-factur-x.html` + `invoice-factur-x.xml`), multi-page executive reports with named cover pages, `target-counter()`/`leader()` Tables of Contents, CSS GCPM footnotes, repeating `<thead>`/`<tfoot>` tables, and inline SVG charts (`multipage-report.html`), two-column CSS Grid resumes (`resume.html`), and RTL/BiDi Arabic, Hebrew, and CJK multilingual notices (`rtl-i18n-document.html`), verified end-to-end in `crates/charta/tests/real_world_templates.rs` for layout geometry, PDF/UA-1, PDF/A-2b/3b, and byte-for-byte determinism.
  - Practical WeasyPrint migration guide (`docs/weasyprint-migration.md`) and reproducible head-to-head benchmark suite (`benchmarks/weasyprint_compare.py`, plus `benchmarks/bench.py --suite`) covering drop-in Python API parity, CSS Paged Media differences, safe offline asset patterns, and warm latency / Rayon batch throughput comparisons.
  - Interactive browser-based WebAssembly playground (`playground/`, `scripts/build_playground.py`, and `.github/workflows/pages.yml` for GitHub Pages) powered by `charta-wasm` with bundled DejaVu fonts, shared preset templates, `PDF/UA-1` / `PDF/A-2b` / `PDF/A-3b` Factur-X toggles, custom `.ttf`/`.otf`/`.woff2` font upload, live PDF preview/download, and 2x SHA-256 determinism verification.
- **Enterprise PDF & i18n (Milestone 13):**
  - PDF/A-2b (`PdfStandard::PdfA2b`, ISO 19005-2 Level B) and PDF/A-3b (`PdfStandard::PdfA3b`, ISO 19005-3 Level B) archival conformance validated by `krilla`'s `Archival::A2_B` / `Archival::A3_B` validators: sRGB `OutputIntent`, `pdfaid:part` / `pdfaid:conformance` XMP metadata, deterministic `PdfDateTime` creation/modification dates (explicit, `<meta name="dcterms.created">`/`creation-date`, or `PdfDateTime::EPOCH` fallback), and automatic PDF/A image-interpolation suppression.
  - Embedded file attachments (`PdfAttachment`, `AttachmentRelationship`, `PdfAttachment::factur_x` / `zugferd`, and declarative `<link rel="attachment">`) emitting `/EmbeddedFiles`, `/AF`, `/AFRelationship`, MIME subtypes, descriptions, and modification dates for Factur-X / ZUGFeRD 2.x hybrid electronic invoices across Rust, CLI (`--pdf-a2b`, `--pdf-a3b`, `--creation-date`, `--attach`, `--attach-factur-x`), Python (`Attachment`, `pdf_standard="pdf/a-3b"`), and WASM (`setPdfStandard`, `setCreationDate`, `addAttachment`, `addFacturX`).
  - Full RTL / BiDi & complex script support: CSS `direction` (`ltr`/`rtl`), `unicode-bidi` (`normal`/`embed`/`isolate`/`bidi-override`/`isolate-override`/`plaintext`), `text-align: start | end` (with `start` default), logical box properties (`margin-inline-start/end`, `margin-block-start/end`, `padding-inline-start/end`, `padding-block-start/end`, `border-inline-start/end`), HTML `dir="rtl|ltr|auto"`, `<bdi>`, `<bdo>`, and inherited `lang` wired into `parley` `BaseDirection`, `Language` (`locl` shaping), and BiDi isolate/override controls (with PDF/A-safe `.notdef` filtering); RTL right-side outside list markers, right-to-left table columns & collapsed borders, mirrored RTL flex row flow, and PDF `/ViewerPreferences` `/Direction /R2L` verified across Arabic, Hebrew, and CJK (Chinese/Japanese/Korean).
  - Pure-Rust WebP raster image support (VP8 lossy and VP8L lossless via `imagesize` + `krilla::image::Image::from_webp`) across `<img>`, `data:image/webp;base64,...`, local `base_dir` files, CSS `background-image`, `list-style-image`, and PDF/A-2b/3b.
  - External `<link rel="stylesheet">` and recursive CSS `@import` resolution preserving exact document cascade order alongside `<style>` and `extra_stylesheets`, honoring print `media` queries and `rel="alternate stylesheet"` exclusion, supporting `data:text/css` URIs everywhere (including `wasm32`), enforcing opt-in `base_dir` filesystem isolation, skipping remote `http://`/`https://` URLs offline, and guarding against `@import` cycles.
- **Positioning, Floats & Book Paged Media (Milestone 12):**
  - CSS positioning (`position: relative | absolute | fixed`, `top`/`right`/`bottom`/`left`/`inset` with negative lengths/percentages/`calc()`, and `z-index` stacking contexts): relative visual offsets preserving normal-flow space, out-of-flow absolute placement against the nearest positioned ancestor's padding box (with shrink-to-fit sizing, `left+right`/`top+bottom` stretching, `margin: auto` centering, and nested absolutes), fixed elements repeated on every non-blank page (with PDF/UA artifact tagging on continuation pages), and CSS 2.1 Appendix E `z-index` layer compositing.
  - Generated Tables of Contents via CSS GCPM `target-counter(attr(href), page [, <style>])`, `target-counters()`, `target-text()`, and `leader(dotted | solid | space | "<string>")` resolved in Phase 2 against final display page numbers (honoring `counter-reset: page`), with vertically aligned leader columns, flush-right page numbers, and clickable internal `#id` PDF links.
  - CSS floats (`float: left | right | none`) and `clear: left | right | both | none` with `parley` progressive variable-width line wrapping around active left/right floats, shrink-to-fit sizing, BFC float containment (`overflow: hidden`), and page-break handling.
  - CSS GCPM footnotes (`@page { @footnote { ... } }`, `float: footnote`, `::footnote-call`, `::footnote-marker`, `vertical-align: super | sub`, and `counter(footnote)` including per-page `@page { counter-reset: footnote }`) with bottom-of-page area reservation and call/body co-pagination.
- **Everyday CSS & Typography (Milestone 11):**
  - `text-decoration` shorthand and longhands (`text-decoration-line`, `text-decoration-style` including `solid`/`double`/`dashed`/`dotted`/`wavy`, `text-decoration-color`, `text-decoration-thickness`) with CSS ancestor-color propagation and font-metrics positioning (`<u>`/`<ins>`/`<s>`/`<del>` UA defaults).
  - `white-space` (`normal`, `nowrap`, `pre`, `pre-wrap`, `pre-line`, `break-spaces`), `overflow-wrap`/`word-wrap` (`normal`, `break-word`, `anywhere`), `word-break` (`normal`, `break-all`, `keep-all`), `text-transform: capitalize`, and `text-indent` (lengths, percentages, `calc()`, negative hanging indents) wired natively into `parley`.
  - `overflow: hidden | clip` rounded-corner padding-box clipping, `opacity` isolated transparency groups (block + inline + pagination-safe), and `visibility: hidden | collapse` (preserving layout space while honoring descendant `visibility: visible` overrides).
  - `::before` and `::after` pseudo-elements (including legacy `:before`/`:after`, inline and block display modes, `attr()`, `var()`, and scoped CSS document counters via `counter-reset`/`counter-increment`/`counter()`).
  - Full `list-style` / `list-style-type` (`disc`, `circle`, `square`, `decimal`, `decimal-leading-zero`, `lower-roman`, `upper-roman`, `lower-alpha`, `upper-alpha`, custom strings, `none`), `list-style-position` (`outside` hanging gutter & `inside`), `list-style-image` (`url()`), and HTML `<ol start reversed type>` / `<li value>` attributes with synchronized PDF/UA `ListNumbering`.
  - Multi-layer `background-image` (`linear-gradient`, `repeating-linear-gradient`, `radial-gradient`, `repeating-radial-gradient`, `conic-gradient`, `url()`), `background-size`, `background-position`, `background-repeat`, and full `background` shorthand rendered via native PDF shadings and clipped image tiling.
  - Pure-vector outset and inset `box-shadow` (crisp and multi-shell blurred with rounded corners and even-odd cutout clipping) and 2D `transform` (`translate`, `scale`, `rotate`, `skew`, `matrix`) + `transform-origin` across blocks, flex/grid, tables, and replaced media.

## [0.1.1] - 2026-12-20

### Documentation & Release Engineering
- Updated root `README.md` and npm `charta-pdf` WASM documentation with accurate `charta-pdf` package references, verified Rust (`Engine::render_html_with`) and JS/TS API snippets, badges, and package install tables across crates.io, PyPI, npm, and GitHub Releases.
- Hardened the release workflow with idempotent registry publishing, automatic crates.io HTTP 429 rate-limit retries, and repository-visibility-aware npm provenance flags.

## [0.1.0] - 2026-12-20

### Added
- **Pure-Rust HTML+CSS Paged Media to PDF Engine** (`charta-pdf`, `charta-dom`, `charta-css`, `charta-layout`, `charta-paint`, `charta-pdf-backend`, `charta-cli`) with `#![forbid(unsafe_code)]`, zero browser/C dependencies, byte-for-byte deterministic PDF output, and explicit resource budgets (`max_dom_nodes`, `max_pages`, `max_nesting_depth`).
- **Arena DOM & CSS Cascade:** `html5ever` flat arena DOM, `cssparser` stylesheet engine, `@media print`, `@page`, O(1) sibling index (`DomIndex`), rightmost-tag `RuleIndex`, CSS custom properties (`--*`, `var()`), and dimensional `calc()`/`min()`/`max()`/`clamp()`.
- **Fragmentation-First Layout & Paged Media:** `parley` text shaping and line-level `orphans`/`widows` pagination, full HTML tables (`colspan`/`rowspan`, `auto`/`fixed`, `border-collapse`, repeating `<thead>`/`<tfoot>`), Flexbox and CSS Grid (`taffy`), PNG/JPEG/inline-SVG media with `object-fit`, all 16 `@page` margin boxes, named pages, `running()`, `string-set`, `counter(page|pages)`, URI/`#id` links, Named Destinations, and `/Outlines` bookmarks.
- **Web Fonts (`@font-face`):** Pure-Rust TTF/OTF/TTC/WOFF/WOFF2 loading (`wuff`), `data:` URI & file loading, per-document font isolation, and explicit font registration (`Engine::register_font` / `register_font_with_family`).
- **PDF/UA-1 (ISO 14289-1) Accessibility & XMP Metadata:** Zero-overhead-when-off structure tree tagging (`PdfStandard::{Standard, Tagged, PdfUa1}`), artifact tagging for margin boxes/borders/decorative media/repeated headers, strict `Accessibility::UA1` validation, and XMP metadata extraction/overrides across Rust, CLI, Python, and WASM.
- **Performance, Profiling & Fuzzing:** Lock-free Rayon parallelism across selector matching, tables, margin boxes, painting, and batch rendering; built-in stage profiler, folded stacks, and interactive SVG flamegraphs (`--profile`, `--flamegraph`, `--folded`); `cargo-fuzz` targets and in-workspace adversarial stress suite.
- **Python Bindings (`charta-pdf` PyO3 `abi3-py39` wheel on PyPI):** Drop-in WeasyPrint-compatible `HTML`/`CSS` API (`from charta import HTML, CSS`) plus `Engine`, `render`, `render_batch`, and `render_profiled` with GIL release.
- **WebAssembly (`charta-pdf` on npm / `crates/charta-wasm`):** Pure-Rust `wasm32-unknown-unknown` builds for browsers/edge (`js` via `wasm-bindgen`, multi-target `web`/`bundler`/`nodejs` npm package) and standalone runtimes (`raw-abi` zero-import ABI), verified byte-for-byte SHA-256 identical to native `x86_64`.
- **Release & Distribution Automation:** GitHub Actions CI & release pipelines (workspace, Python wheels, npm WASM package, crates.io publishing, cross-platform CLI binaries), release preflight validator, and multi-page visual-diff / determinism regression harness.
