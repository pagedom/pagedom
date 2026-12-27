# Pagedom — Performance & Memory Optimization Plan

A living, version-independent, benchmark-driven performance plan.

Companion plans:
- [refactor-plan.md](refactor-plan.md) — Security hardening, bug fixes, DRY consolidation & module decomposition.
- [feature-plan.md](feature-plan.md) — Closing remaining WeasyPrint gaps & next-gen features.

Each step is scoped as **1 self-contained chat / PR** and must be verified against both speed/memory metrics and byte-for-byte PDF determinism.

## Performance Invariants & Measurement Protocol

- **Determinism gate:** Every step must preserve byte-for-byte identical PDF output across repeated runs and between `x86_64` and `wasm32`:
  ```powershell
  python benchmarks/bench.py --engine pagedom --check-determinism --pdf-ua
  ```
- **Stage-level profiling:** Use the built-in profiler (`pagedom-cli --profile --runs 10` and `--flamegraph`) before and after each step to verify per-stage deltas (`dom`, `css`, `layout`, `paint`, `pdf`).
- **Safety gate:** Keep `#![forbid(unsafe_code)]`, zero clippy/fmt warnings, and `cargo test --offline` green on every step.

## Progress Tracker

- [ ] **Step P0:** Capture baseline numbers & add targeted performance stress fixtures
- [ ] **Step P1:** CSS cascade indexing (`by_id`/`by_class`), `@property` fast path & `OwnedOrRef` boxing
- [ ] **Step P2:** `ComputedStyle` slimming (~1.5–2 KB → ~250B) & `Arc<ComputedStyle>` sharing into layout
- [ ] **Step P3:** Layout `O(N^2)` elimination & move-instead-of-clone hot paths
- [ ] **Step P4:** Redundant layout, shaping, font-discovery & media-decode pass elimination
- [ ] **Step P5:** Paint `DrawCommand` slimming (~280B → ≤88B) & PDF backend caching/zero-copy
- [ ] **Step P6:** `Document`, Facade, WASM & Python zero-copy and caching wins

---

## Step P0: Baseline Capture & Targeted Stress Fixtures
**Goal:** Establish repeatable before/after numbers for the exact bottlenecks targeted in Steps P1–P6 so every optimization is proven by data.

- **Files:** `benchmarks/bench.py`, `benchmarks/corpus/`
- **Tasks:**
  - [ ] Run `python benchmarks/bench.py --engine pagedom --check-determinism` and `pagedom-cli --profile --runs 10` on the existing corpus and record median stage timings (`dom`, `css`, `layout`, `paint`, `pdf`) and peak RSS.
  - [ ] Add (or script-generate) 5 targeted micro-benchmarks covering the worst-case patterns found in the review:
    1. **Utility-CSS heavy** (1,500+ `.class` rules, 2,000+ DOM nodes, `@property` active) → measures **P1 & P2**.
    2. **Large paginated table** (500+ rows × 10 cols, repeating `<thead>`, cell links) → measures **P2 & P3**.
    3. **Repeated-image & tiled-background report** (20 pages, shared header logo + tiled CSS `background-image`) → measures **P4 & P5**.
    4. **Inline-SVG + custom `@font-face` report** (20 inline SVGs + registered custom fonts) → measures **P4 & P5**.
    5. **Repeated WASM / `Document::overlay` workload** (50 renders reusing `CoreWasmEngine` with 5 MB registered resources, plus 50-page watermark overlay) → measures **P6**.
- **Acceptance Criteria:**
  - Baseline table recorded so every subsequent step logs concrete `before -> after` deltas.

---

## Step P1: CSS Cascade Indexing, `@property` Fast Path & `OwnedOrRef` Boxing
**Goal:** Eliminate `O(nodes × rules)` cascade scans on modern utility stylesheets, stop cloning custom-property `HashMap`s on every node, and shrink `OrderedDecl` by ~4×.

- **Files:** `crates/pagedom-css/src/cascade.rs`, `parser.rs`, `selector.rs`, `vars.rs`, `counter_style.rs`
- **Tasks:**
  - [ ] **Add `by_id` and `by_class` buckets to `BucketSet`** (`cascade.rs:88-110`, `selector.rs:573-576`):
    - Index each selector under its rightmost compound selector's `#id` first, else first `.class`, else `tag`, else `universal`.
    - On lookup in `collect_sheet`, probe `by_id` (for `el.id()`), `by_class` (for each token in `el.classes()`), `by_tag`, and `universal`, deduplicating rule matches without linear `.iter_mut().find()` scans (`cascade.rs:1756`).
  - [ ] **Fix dead `@property` fast path** (`cascade.rs:623-627`, `L2129-2144`):
    - When `!has_custom`, avoid `parent_vars.clone()` and full `PropertyRegistry` iteration per element by reusing `inherit_vars_with_registry` (once non-inheriting properties hold initial values, share `Arc<HashMap<...>>` with zero clones).
  - [ ] **Shrink `Property` & `OwnedOrRef<'a>`** (`parser.rs:210-462`, `cascade.rs:1636-1653`):
    - Box large `Property` variants (`RawBackgroundShorthand`, `RawClipPath`, `MarginBoxLengths`, `BoxLengths`, `BorderRadiusLengths`, `BorderShorthand`).
    - Change `OwnedOrRef::Owned(Property)` to `OwnedOrRef::Owned(Box<Property>)` so `size_of::<OwnedOrRef>()` drops from ~200B to 16B and `matched.sort_by_key` (`cascade.rs:1718`) swaps tiny elements.
  - [ ] **Cut per-element overhead in selector & declaration passes:**
    - Skip `DomIndex::build` (`cascade.rs:531`) when no rule uses structural pseudo-classes or `+`/`~` combinators; avoid allocating `el.tag.to_ascii_lowercase()` twice per element (`selector.rs:278, 299`) when already lowercase.
    - Avoid `name.to_ascii_lowercase()` heap allocation per declaration in `parse_property` (`parser.rs:2096`) via stack buffer / ASCII fast path.
    - Track presence flags in Pass 0 of `apply_declarations_with_registry` (`cascade.rs:2121-3213`) to skip Passes 1a/1b when no `font-size`/`color`/`color-scheme`/`direction`/`line-height` declarations matched.
    - Parallelize pseudo-element matching (`cascade.rs:662-956`) via Rayon alongside main element matching.
    - Cache `RuleIndex`/`DomIndex` across `resolve_with_container_sizes` iterations (`cascade.rs:390-411`).
    - Check `slice_might_contain_var` *before* allocating block `String`s in `vars.rs:237-269`; avoid cloning `Vec<String>` symbols per `format_value` call in `counter_style.rs:289-323`; avoid 2× `String` allocs in case-insensitive `[attr*=val i]` (`selector.rs:230-232`).
- **Expected Impact:** 3–10× faster CSS cascade on utility-class stylesheets; major reduction in cascade peak RAM.
- **Acceptance Criteria:**
  - Unit test asserting `size_of::<OwnedOrRef<'_>>() <= 24`.
  - Utility-CSS benchmark shows substantial cascade speedup; determinism check passes.

---

## Step P2: `ComputedStyle` Slimming & `Arc<ComputedStyle>` Sharing
**Goal:** Shrink `ComputedStyle` from ~1.5–2 KB (147 fields, 18+ inline `Vec`s, 7 `String`s) to ~250B and stop cloning full styles 4× per `<td>` across `pagedom-layout`.

- **Files:** `crates/pagedom-css/src/lib.rs`, `cascade.rs`, and `crates/pagedom-layout/src/` (`block.rs`, `inline.rs`, `table.rs`, `taffy_layout.rs`, `forms.rs`, `paged.rs`, `floats.rs`, `positioned.rs`)
- **Tasks:**
  - [ ] **Factor rare / domain-specific fields out of `ComputedStyle` (`pagedom-css/src/lib.rs:1246-1399`) behind `Option<Box<_>>` or `Arc<_>`:**
    - `GridStyle` (template columns/rows/areas, placement, auto-flow)
    - `MulticolStyle` (column count/width/gap/rule/fill/span)
    - `CmykStyle` (7× `Option<CmykColor>` = 168B alone)
    - `EffectsStyle` (`box_shadows`, `text_shadows`, `transform`, `translate`/`scale`/`rotate`, `filter`, `clip_path`, `mix_blend_mode`, `outline`)
    - `PagedStyle` (`page`, `string_set`, `bookmark_*`, `counter_reset/increment/set`, `content`, `running`, `footnote`)
    - `SvgStyle` (`fill`, `stroke`, `stroke_width`, etc.)
    - Pack boolean flags (`margin_*_auto` × 4, `dir_auto`) into a compact bitflags byte.
  - [ ] **Eliminate double-construction in `resolve_styles_inner` (`cascade.rs:565, 613, 1547-1595`):**
    - Replace `vec![ComputedStyle::default(); doc.len()]` with `Vec::with_capacity(doc.len())` / `Option` slots, and share immutable inherited sub-structs (e.g., `font_family`, `font_feature_settings`, `font_variation_settings`, `lang`) via `Arc` so `inherit_from` does cheap `Arc::clone`s instead of heap-cloning 8 `Vec`/`String`s per node.
    - Store `Arc<ComputedStyle>` in `StyleTree` (allowing `NodeData::Text` nodes to share their parent's `Arc` directly with zero allocation!).
  - [ ] **Share `Arc<ComputedStyle>` in `pagedom-layout`:**
    - Store `Arc<ComputedStyle>` on `BlockNode`, `BlockChild::Inline`, `InlineItem::Text`, `TableCell`, `TableRow`, `TableSection`, and `FlexGridNode`.
    - Use `Arc::make_mut` only for the rare mutated elements (`<hr>`, `<fieldset>`, form widgets, HTML `width` attr overrides).
- **Expected Impact:** 5–8× lower style memory footprint; eliminates hundreds of thousands of heap clones during tree building on large tables/documents.
- **Acceptance Criteria:**
  - Unit test asserting `size_of::<ComputedStyle>() <= 384` (target ~256B).
  - Large-table & financial-report benchmarks show lower peak RSS and faster tree-build/cascade stages; byte-for-byte PDF output unchanged.

---

## Step P3: Layout `O(N^2)` Elimination & Zero-Clone Moves
**Goal:** Remove quadratic loops in table/paged/multicol/inline layout and eliminate unnecessary deep clones of fragments, glyph runs, and subtrees.

- **Files:** `crates/pagedom-layout/src/table.rs`, `block.rs`, `inline.rs`, `taffy_layout.rs`, `paged.rs`, `multicol.rs`, `floats.rs`, `positioned.rs`
- **Tasks:**
  - [ ] **Eliminate `O(N^2)` scans:**
    - `table.rs:2891, 2906-2909` (`emit_table_slice`): replace `emitted_cells.contains(&ident)` linear scan with O(1) comparison against the previous slice row `(sr - 1, c)` (zero allocations).
    - `paged.rs:1338-1350`: bucket `explicit_links` by `page_idx` once (O(pages + links) instead of O(pages × links)).
    - `multicol.rs:458-496`: bucket `explicit_links`, `anchors`, and `bookmarks` by `vp_idx` once.
    - `inline.rs:691-725`: replace linear `.iter().position()` in `push_link`/`push_dec`/`push_shadows` with O(1) lookup (e.g. compare last entry / small map when len > threshold).
  - [ ] **Move instead of deep-clone:**
    - `table.rs:3012-3020, 3490-3497`: move single-use `Body` cell fragments out of `laid.body` via `std::mem::take` (cloning only repeating `Header`/`Footer` sections), eliminating both the clone AND the parallel drop pass.
    - `block.rs:4576` (`place_lines`): take owned `ShapedLine`s instead of cloning `line.runs` on every text line in the document.
    - `taffy_layout.rs:1824-1859`, `floats.rs:316-355`, `positioned.rs:258-298`: pass a tiny `BoxOverride` (zeroed margins + explicit width) instead of deep-cloning entire `BlockNode`/`TableNode`/`FlexGridNode`/`ReplacedNode` subtrees.
    - `positioned.rs:416-426`: avoid cloning `block.children` into `normal_children` when no `position: absolute`/`fixed` child exists.
- **Expected Impact:** Eliminates superlinear blowups on large tables/multi-column/link-heavy docs and removes the bulk of layout fragment cloning.
- **Acceptance Criteria:**
  - Large-table benchmark confirms linear scaling and reduced allocations; determinism check passes.

---

## Step P4: Redundant Layout, Shaping, Font & Media Pass Elimination
**Goal:** Stop doing the same work 2–12× per element (re-shaping, re-decoding images, rescanning OS fonts, re-laying out tables/fixed boxes/margin boxes).

- **Files:** `crates/pagedom-layout/src/lib.rs`, `block.rs`, `inline.rs`, `table.rs`, `taffy_layout.rs`, `paged.rs`, `positioned.rs`, `multicol.rs`, `media.rs`, `hyphenation.rs`, `accessibility.rs`
- **Tasks:**
  - [ ] **Font & Media caching:**
    - `lib.rs:317-335` (`FontContext::isolated_copy`): clone the base font registry / share pre-discovered OS font index instead of calling `make_parley_font_context` (OS font scan + 10 fallback script prewarms) on every document with `@font-face`.
    - `lib.rs:258-277, 909-910`: store `Arc<[u8]>` alongside `Blob<u8>` at font registration time so `custom_font_bytes` / `custom_font_aliases` are O(1) `Arc::clone`s (or computed lazily only when SVGs exist).
    - `media.rs:499-618`: add a per-document decoded-image cache (`HashMap<String, Option<(ImageSource, Pt, Pt)>>`) sharing `Arc<Vec<u8>>` so repeated `<img>` / `background-image: url(...)` logos/icons are read and header-decoded once.
  - [ ] **Eliminate redundant layout & shaping passes:**
    - `taffy_layout.rs:1530-1567`: reuse `measure_session` for `inline-flex`/`inline-grid` instead of dropping it and creating an empty `TaffySession::new()`.
    - `taffy_layout.rs:761, 1104, 2147`: cache `layout_unpaginated_table` output in `TaffySession` between Taffy measure and emit phases.
    - `block.rs:4228-4292`: avoid laying out every footnote twice when `footnote_counter_reset.is_some()`.
    - `lib.rs:1040-1047`: break immediately on `converged` in `resolve_container_queries_in_layout` instead of running one extra `resolve_with_container_sizes`.
    - `positioned.rs:531-560`: cache laid-out `position: fixed` fragments keyed by `PageStyle` content box geometry instead of re-shaping from scratch on every page.
    - `paged.rs:530-531`: wrap `PageMarginJob`'s `entry_strings` and `entry_running` in `Arc` (using `Arc::make_mut` only on pages with events); avoid `page.fragments.insert(0, ...)` shifting (`paged.rs:374-397`) by prepending once or keeping a background prefix.
    - `inline.rs:2254-2344`: cache `font_covers_text` / `resolve_special_glyph` / `resolve_ellipsis_glyph` results per `(font_family, font_size, weight, style)` instead of building a throwaway `parley::Layout` per list item/hyphenated block.
    - `block.rs:253-265`: index `id -> text` lazily once instead of `O(N)` full DOM scan per `target-text()`.
    - `block.rs:2913, 4587-4741`: memoize lookahead first-paragraph / `measure_min_start_height` shaping across nested `div > div > div > p` wrappers so the first paragraph isn't shaped `O(depth)` times.
  - [ ] **Micro-allocation cleanup:**
    - `hyphenation.rs:239-351, 438, 453-459`: use stack buffers for words `<= 62` chars (cutting 5 heap `Vec` allocs per word), remove redundant `is_unbreakable_token` (5 extra scans already covered by `is_word_letter`), precompute `last_letter_idx` (O(n) instead of O(n²)), return `Cow<'_, str>` from `strip_soft_hyphens`.
    - `accessibility.rs:220, 405-558`: limit `extract_document_metadata` to `<html>`/`<head>` (don't scan full `<body>`), borrow `active_lang: Option<&str>`, and use `eq_ignore_ascii_case` instead of allocating `el.tag.to_ascii_lowercase()` per element.
- **Expected Impact:** Dramatic speedups on repeated-logo reports, `@font-face` docs, flex/grid/table hybrids, and hyphenated long-form books.
- **Acceptance Criteria:**
  - Repeated-image and inline-SVG/`@font-face` benchmarks show major layout & font-stage speedups; determinism check passes.

---

## Step P5: Paint `DrawCommand` Slimming & PDF Backend Hot-Path Optimization
**Goal:** Shrink `DrawCommand` by >3×, eliminate per-tile 128-bit FNV-1a image re-hashing, stop rescanning OS fonts on inline SVGs, and cut per-glyph-run allocations in PDF emission.

- **Files:** `crates/pagedom-paint/src/lib.rs`, `crates/pagedom-pdf-backend/src/lib.rs`
- **Tasks:**
  - [ ] **Slim `DrawCommand` (`pagedom-paint/src/lib.rs:25-152, L373, L608-661`):**
    - Introduce `PaintedGlyphRun` omitting layout-only fields (`x_offset`, `baseline_offset`, `advance`, `decorations`, `visible`, `text_shadows`, `link_href`, `struct_node`, `link_struct_node`) and sharing `Arc<GlyphRunData>` (`font`, `text`, `glyphs`) across the 9 blurred `text-shadow` passes.
    - Box large variants (`DrawGlyphRun(Box<...>)`, `PushClipPath(Box<...>)`).
    - Replace imperative `SetActiveCmyk` commands with self-contained color payloads on color-bearing commands (also reduces total command count).
  - [ ] **O(1) image/SVG cache key fast path (`pagedom-pdf-backend/src/lib.rs:1325-1386, 2312-2357`):**
    - Add a `HashMap<usize, ImageCacheKey>` / `SvgCacheKey` keyed by `Arc::as_ptr(bytes) as usize` (matching `blob_hashes` for fonts) so tiled `background-image`s (up to 65,536 tiles) and multi-page logos hash each `Arc<Vec<u8>>` buffer **once** instead of per draw, while preserving content-hash deduplication and full determinism.
  - [ ] **Fix `resolve_svg_fontdb` (`pagedom-pdf-backend/src/lib.rs:2390-2476`):**
    - Clone `shared_svg_fontdb()` instead of calling `db.load_system_fonts()` from scratch on every document when `metadata.svg_fonts` is non-empty.
    - Pass `Arc<[u8]>` zero-copy instead of `Arc::new(blob.to_vec())`.
    - Return `&ResolvedSvgFontDb` instead of cloning `aliases: Vec<(String, String)>` on every `DrawImage(Svg)`.
  - [ ] **Cut PDF emission hot-loop allocations & add optional parallel pre-decode:**
    - Reuse a page-scoped `glyph_buf: Vec<PdfGlyph<'_>>` across `DrawGlyphRun` calls (`L1220-1227`) and avoid `Vec` allocation on every variable-font cache lookup (`L2268-2276`).
    - Store `PdfAttachment::data` as `Arc<[u8]>` to avoid full-buffer clone at `L1632`.
    - Under an optional `parallel` feature in `pagedom-pdf-backend`, collect unique image/SVG keys across pages and pre-decode `KrillaImage::from_*` / `usvg::Tree::from_data` in parallel via Rayon before the sequential `krilla::Document` emission loop (100% deterministic).
- **Expected Impact:** >3× smaller display lists, massive speedup on tiled backgrounds & SVG-heavy docs, lower peak RSS during PDF serialization.
- **Acceptance Criteria:**
  - Unit test asserting `size_of::<DrawCommand>() <= 96`.
  - Tiled-image and inline-SVG benchmarks show large paint/PDF speedups; determinism check passes.

---

## Step P6: `Document`, Facade, WASM & Python Zero-Copy & Caching Wins
**Goal:** Eliminate redundant full-buffer clones across `Engine`, `Document`, WASM linear memory, and Python FFI.

- **Files:** `crates/pagedom/src/lib.rs`, `crates/pagedom/src/document.rs`, `crates/pagedom-wasm/src/lib.rs`, `crates/pagedom-py/src/lib.rs`, `crates/pagedom-cli/src/main.rs`
- **Tasks:**
  - [ ] **WASM zero-copy resources & peak-memory reduction (`pagedom-wasm/src/lib.rs:67-74, 228-230`):**
    - Store `resources: Arc<MemoryResourceLoader>` in `CoreWasmEngine`, mutating via `Arc::make_mut` on `register_resource` and passing `Arc::clone` in `effective_options()` (O(1) instead of deep-cloning every registered image/font/CSS on every render).
    - Add consuming `WasmRenderResult::takePdf()` (moving `self.pdf` out via `std::mem::take`) so edge workers under 128 MB RAM don't double peak memory on `.pdf` access.
  - [ ] **`Document` zero-copy fixes (`crates/pagedom/src/document.rs:451, 541-587`):**
    - Fix `Document::overlay` double-cloning of `base_dl.commands` (`L568` + `L584`) and pre-rewrite the `ov_len` unique overlay pages once before the page loop.
    - Store indices into `merged_attachments` in `Document::merge`'s dedup map instead of cloning up to 64 MiB `att.data`.
  - [ ] **Facade fast paths (`crates/pagedom/src/lib.rs:342-442`):**
    - Avoid building and discarding `Document`/`PageInfo`/`fragment_bounds` in `render_html_with_diagnostics` and `PagedomEngine::renderHtml`/`renderHtmlWithCss`; take ownership of `diagnostics` instead of cloning.
    - Route `Engine::render_html_with` through a unified internal pipeline that skips `Instant::now()` / `Stopwatch` syscalls when profiling is disabled.
  - [ ] **Python & CLI throughput:**
    - Add `Engine.register_resource(url, data)` in `pagedom-py` backed by `Arc<MemoryResourceLoader>` so repeated Python renders don't copy resource dicts across FFI on every call.
    - Optionally add multi-file batch mode in `pagedom-cli` leveraging `Engine::render_batch` across Rayon workers.
- **Expected Impact:** Eliminates multi-megabyte per-render copies in WASM/Python and cuts `Document::overlay` memory/CPU in half.
- **Acceptance Criteria:**
  - Repeated-WASM and 50-page overlay benchmarks confirm expected speedup and memory reduction; full test suite & `scripts/check_release.py` pass.
