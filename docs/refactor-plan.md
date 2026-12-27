# Pagedom — Hardening, Correctness & Refactoring Plan

A living, version-independent execution plan for **security, bug fixes, DRY consolidation, and module decomposition**.

Companion plans:
- [feature-plan.md](feature-plan.md) — Closing remaining WeasyPrint gaps & next-gen features.
- [perf-plan.md](perf-plan.md) — Benchmark-driven speed & memory optimizations.

Each step is scoped as **1 self-contained chat / PR** with clear boundaries, acceptance criteria, and verification gates.

## Global Invariants (Enforce on Every Step)

- `#![forbid(unsafe_code)]` across all 7 workspace crates (and `deny(unsafe_code)` outside `mod raw_abi` in `pagedom-wasm`).
- Zero warnings under `cargo test --offline`, `cargo clippy --workspace --all-targets`, `cargo fmt --check`, and `wasm32-unknown-unknown` builds.
- Byte-for-byte deterministic PDF output across `x86_64` and `wasm32`.
- Keep each step green before starting the next; record user-visible fixes in `CHANGELOG.md` as they land.

## Progress Tracker

### Wave 1 — Security, Stability & Correctness
- [x] **Step 1:** Consolidate & harden asset, `data:` URI, and WOFF loading (`base_dir` traversal/UNC SSRF)
- [ ] **Step 2:** Crash, hang, DoS, finiteness & `x86_64`/`wasm32` determinism hardening
- [ ] **Step 3:** CSS parser, selector & cascade spec fixes (+ unit tests for `values`/`visual`/`property`)
- [ ] **Step 4:** Layout, paint, PDF/UA, `Document`, CLI, Python & WASM correctness fixes

### Wave 2 — DRY Consolidation & Module Decomposition
- [ ] **Step 5:** Decompose `pagedom-css` into domain submodules & unify property/counter/unit tables
- [ ] **Step 6:** Extract `box_model.rs` & `unpaginated.rs` and decompose `pagedom-layout/src/block.rs`
- [ ] **Step 7:** Decompose remaining `pagedom-layout` monoliths (`inline`, `table`, `taffy_layout`, `paged`, `media`, `book`, `hyphenation`)
- [ ] **Step 8:** Decompose `pagedom-paint` & `pagedom-pdf-backend` into cohesive submodules + unit tests
- [ ] **Step 9:** Clean up `pagedom`, `pagedom-cli`, `pagedom-py`, `pagedom-wasm` & release/npm scripts

*(For speed & memory optimizations, see [perf-plan.md](perf-plan.md); for net-new features, see [feature-plan.md](feature-plan.md).)*

---

## Wave 1 — Security, Stability & Correctness

### Step 1: Consolidate & Harden Asset, `data:` URI, and WOFF Loading
**Goal:** Eliminate the 3× copy-pasted asset/data-URI loaders and close the `base_dir` local file disclosure, Windows UNC SSRF, and decompression/allocation DoS bugs in one place.

- **Files:**
  - `crates/pagedom-layout/src/resources.rs` (canonical home)
  - `crates/pagedom-layout/src/diagnostics.rs` (`is_remote_url`)
  - `crates/pagedom-layout/src/media.rs` (L499–661, L827–852)
  - `crates/pagedom-layout/src/fonts.rs` (L71–85, L202–281)
  - `crates/pagedom-layout/src/paged.rs` (L1153), `crates/pagedom-layout/src/book.rs` (L639–640)
  - `crates/pagedom/src/lib.rs` (L198–210, L666, L696–748, L804–890, L934–1026)
- **Tasks:**
  - [x] Implement a single `decode_data_uri(url, max_bytes)` in `resources.rs` checking payload length *before* allocating base64/percent-decoded buffers (case-insensitive `data:` prefix).
  - [x] Implement a single `AssetContext::load_local_bytes(url, max_bytes)` in `resources.rs` (gated with `#[cfg(not(target_arch = "wasm32"))]`):
    - Reject remote/non-file schemes and protocol-relative URLs (`//...` UNC paths on Windows).
    - Strip `?query`/`#fragment`, percent-decode safely, reject absolute paths and `..` escapes, canonicalize `base_dir` and `candidate`, and require `canonical_candidate.starts_with(&canonical_base)`.
    - Read via bounded `File::take((max_bytes + 1) as u64)` instead of TOCTOU `metadata().len()` + `fs::read()`.
  - [x] Make `diagnostics::is_remote_url` zero-alloc (prefix `eq_ignore_ascii_case`) and recognize protocol-relative `//` and non-file schemes (`ftp://`, etc.).
  - [x] Validate WOFF1/WOFF2 header uncompressed size against `MAX_FONT_BYTES` *before* calling `wuff::decompress_woff*` in `fonts.rs`.
  - [x] Return a distinct size-limit result from `AssetContext::load_virtual` (stop falling through silently to `base_dir` / `MissingResource`).
  - [x] Fix unreachable `MAX_IMPORT_DEPTH` check (`pagedom/src/lib.rs:666` vs `:696`), emit diagnostics on non-UTF-8 CSS and malformed `data:` CSS/font URIs, and unify `Mutex` poison recovery (`PoisonError::into_inner`) in `Engine::register_font*` and `DiagnosticCollector`.
  - [x] Thread the real `AssetContext` into `render_margin_box_into` (`paged.rs:1153`) and `emit_footnote_area` (`book.rs:639-640`).
- **Acceptance Criteria:**
  - Regression tests prove `/etc/passwd`, `C:\Windows\win.ini`, `file:///...`, `../../secret`, symlink escapes, and `//host/share/x` are blocked when `base_dir` is set, while valid relative assets succeed.
  - Oversized `data:` URIs and WOFF headers fail fast without unbounded allocation.
  - Zero duplicate `decode_data_uri`/`percent_decode`/`load_local_asset` implementations remain.

---

### Step 2: Crash, Hang, DoS, Finiteness & Cross-Platform Determinism Hardening
**Goal:** Eliminate every known panic, infinite loop, stack/memory DoS vector, non-finite float hazard, and the `x86_64`-vs-`wasm32` determinism bug.

- **Files:**
  - `crates/pagedom-pdf-backend/src/lib.rs` (L1147–1262, L1465, L2210, L2503–2690, L2740–2989)
  - `crates/pagedom-paint/src/lib.rs` (L1589–1606)
  - `crates/pagedom-layout/src/media.rs` (L702–778, L814–825), `inline.rs` (L2053–2074, L2670–2675), `table.rs` (L781–803, L1643–1661, L1894–1897), `taffy_layout.rs` (L581–632, L1761), `lib.rs` (L935–989), `book.rs`
  - `crates/pagedom-css/src/counter_style.rs` (L472–491, L1070–1080), `parser.rs` (L1117–1228), `color4.rs` (L278–336, L480–482, L594–717), `selector.rs` (L621–684, L1026–1086), `values.rs`, `visual.rs`, `calc.rs`, `container.rs`, `modern.rs`
  - `crates/pagedom-dom/src/lib.rs` (L20–22, L298–341, L568–625), `parser.rs` (L100)
- **Tasks:**
  - [ ] Fix UTF-8 slicing panics:
    - `rewrite_svg_font_family_aliases`: compare via `.as_bytes().get(..N)` + fix tag/attr context boundaries and outer-quote handling.
    - `media.rs::extract_xml_attr`: skip the tag name cleanly (fixing the bug that ate `'w'` in `<svg width="200">`), advance by UTF-8 char boundary, handle `>` inside quotes, and verify `<svg` presence when `hint_svg` is true.
    - `inline.rs::find_word_abs_start` and `extract_run_groups`: clamp/validate UTF-8 char boundaries before slicing.
  - [ ] Fix `f32` infinite loops:
    - `pagedom-paint::emit_background_image`: check `.is_finite()` and compute `start_x`/`start_y` via `rem_euclid` (eliminating `while x > ...` hang and off-screen tile exhaustion).
    - `pagedom-pdf-backend::build_wavy_line_path`: check `.is_finite()`, guard `half_wave` against precision stall, and cap total wave segments.
  - [ ] Close CSS/DOM DoS vectors:
    - Cap `CounterPad::min_length` (e.g. `<= 128`) and output bytes in `apply_pad`.
    - Enforce a 16 KiB expanded byte limit in CSS Nesting (`substitute_nesting_selector` / `resolve_nested_selector_list`).
    - Thread `MAX_COLOR_DEPTH = 32` through `parse_color`/`color-mix`/`light-dark`/relative colors, and check `depth > MAX_CHANNEL_EXPR_DEPTH` at top of `parse_channel_unary`.
    - Make `Document::write_xml_node` iterative with an explicit stack; guard `Document::append_child(x, x)` self-cycles and clamp `max_nodes` below `u32::MAX`.
    - Add `(node_idx, rest_idx)` memoization to `Selector::matches_prefix` and enforce `MAX_COMBINATORS = 64`.
  - [ ] Fix `x86_64` vs `wasm32` determinism bug: replace `CONTAINER_SIZE_RECORDER` `thread_local!` with an explicit collector threaded through layout and merged deterministically from Rayon table workers.
  - [ ] Add `.is_finite()` checks across CSS lengths/angles/ratios/`calc`/`CmykColor::with_alpha`/`ColorMatrix`, HTML `<td width="inf">`, SVG `viewBox`, and PDF backend path/stroke/gradient/glyph/singular-transform handlers.
  - [ ] Replace all 11 remaining production `.unwrap()`/`.expect()` calls with safe pattern matching (`try_into`, `if let Some`).
- **Acceptance Criteria:**
  - Dedicated stress/fuzz regression tests cover non-ASCII SVGs with font aliases, `<svg width="200">`, `pad: 2147483647 "0"`, 28-deep `& &` nesting, 100-deep `color-mix()`, 20-combinator selectors, `background-position: 1e8pt 0`, `<td width="inf">`, and `@container` inside a 64-cell table (verified identical with and without `parallel`).
  - `grep` confirms 0 `.unwrap()`/`.expect()` in production code across all workspace crates.

---

### Step 3: CSS Parser, Selector & Cascade Spec Correctness
**Goal:** Fix systemic `!important` failures, selector/media/layer/var/page bugs, and close the unit test void in `values.rs`, `visual.rs`, and `property.rs`.

- **Files:**
  - `crates/pagedom-css/src/parser.rs`, `selector.rs`, `cascade.rs`, `vars.rs`, `counter_style.rs`, `values.rs`, `visual.rs`, `modern.rs`, `property.rs`, `calc.rs`
  - `crates/pagedom-dom/src/lib.rs`, `crates/pagedom-dom/src/parser.rs`
- **Tasks:**
  - [ ] Fix `!important` across all 25+ affected properties by stripping trailing `!important` in `StyleDeclarationParser` before dispatching to `parse_property` (or stopping loops before `!`).
  - [ ] Change `CompoundSelector.id: Option<String>` to `ids: Vec<String>` (fixing `#a#b` matching and `#hero#hero` specificity) and disallow type/universal selectors after class/ID/attr.
  - [ ] Fix `parse_media_matches_print` for compound feature queries (`@media (min-width: ...) and (...)`) and `@import ... layer;`.
  - [ ] Pass computed `layer_ranks` into `CounterStyleRegistry::from_rules` so nested `@layer a.b` ranks below `@layer a`.
  - [ ] Fix cascade & variable bugs:
    - Update `root_font_size`/`root_line_height` before resolving `rem`/`rlh` on `<html>`.
    - Preserve absolute `line-height` length inheritance (`LineHeight::Number(f32) | LineHeight::Length(Pt)`) and handle `font-size: 0`.
    - Make cyclic CSS custom properties guaranteed-invalid even when a fallback exists (`vars.rs`).
    - Fix `@page` bugs: tuple `(rule_order, mb_idx)` ordering (remove `* 64`), resolve `@page` viewport units after `size:`/`margin:`, preserve literal vs `var()` declaration order, fix `@footnote` border override + logical borders, validate trailing tokens/`!important` in `PageBodyParser`.
    - Reset `background-clip`/`background-origin` in `background` shorthand (and fix multi-layer `repeat`), reset `line` in `text-decoration` shorthand.
    - Fix `CounterSystem::Additive` negative formatting, strictly decreasing weights (`w >= p`), reversed `pad`, and trailing garbage checks.
    - Fix dirty outer-state mutation inside failed `try_parse` in radial/conic gradients, trailing tokens in `minmax`/`repeat`/gradients, negative blur in `box-shadow`, negative `drop-shadow` unit variants, `calc` percentages in `bleed`/`column-width`, unary `+/-` before parens/fns in `calc`, `@property` comment/`!important` handling, `target-counters` separator, duplicate `page` size/orientation, and ASCII whitespace in `classes()`/`AttrOperator::Includes` + XML namespace preservation in `add_attrs_if_missing`.
  - [ ] Add unit test suites (`#[cfg(test)]`) to `values.rs`, `visual.rs`, and `property.rs`.
- **Acceptance Criteria:**
  - Parameterized test verifying `!important` works across every supported CSS property.
  - All new unit tests pass under `cargo test --offline`.

---

### Step 4: Layout, Paint, PDF/UA, `Document`, CLI, Python & WASM Correctness
**Goal:** Resolve the remaining P1/P2 functional bugs across layout, paint, PDF backend, `Document`, CLI, Python, WASM, and packaging scripts.

- **Files:**
  - Layout: `block.rs`, `inline.rs`, `table.rs`, `taffy_layout.rs`, `paged.rs`, `media.rs`, `accessibility.rs`, `forms.rs`, `multicol.rs`, `positioned.rs`, `floats.rs`, `book.rs`, `lib.rs`
  - Paint & PDF: `crates/pagedom-paint/src/lib.rs`, `crates/pagedom-pdf-backend/src/lib.rs`
  - Facade & Bindings: `crates/pagedom/src/document.rs`, `crates/pagedom-cli/src/main.rs`, `crates/pagedom-py/src/lib.rs`, `python/pagedom/__init__.py`, `crates/pagedom-wasm/src/lib.rs`, `crates/pagedom-wasm/Cargo.toml`, `crates/pagedom-py/Cargo.toml`, `scripts/check_release.py`, `scripts/build_npm_package.py`
- **Tasks:**
  - [ ] **Layout:**
    - Use `translate_fragments` in `emit_table_slice`; honor `box-sizing: border-box` in table/block intrinsic & column solvers; group loose `<td>`s; support `break-before/after: left|right`; record anchors after `break-inside: avoid` & recompute geometry on page-margin changes.
    - Fix `block.rs` `min/max-width` & `min/max-height` precedence, relpos continuation pages (block/table/flex), negative `pending_margin_bottom`, float page-break width reset, `switch_page_name` footnote state, and `layout_replaced` `matches_page_box`.
    - Fix `taffy_layout.rs` `known_dimensions.width` in `measure_taffy_leaf`, empty-page `page_has_content`, and `position: absolute` mapping.
    - Fix `inline.rs` `text-align-last` post-hyphenation, tail footnote attachment, RTL `realign_line_*`, `\t` expansion, and `::first-line` width probing/non-text items.
    - Fix `media.rs` inline SVG inline-vs-stylesheet precedence & `max/min-height: %`; `paged.rs` RTL link `x0.min(rx0)` & `saturating_add` page counter; `accessibility.rs` `<dl>` `LI` wrapper, `<body>` attrs, and subtree pruning in diagnostics; `forms.rs` `%` widths, `<meter optimum>`, `borders.widths()`, decorative tags; `multicol.rs` GCPM/fixed/ToC propagation; `positioned.rs` nested `fixed`/`absolute` & fixed anchors; forward `CounterEnv` + `counter_styles()` into tables/flex/grid/footnotes; respect `PushTransform` in `collect_box_overflow_diagnostics`.
  - [ ] **Paint & PDF Backend:**
    - Emit empty `/Outlines` for all `is_pdf_ua()` standards (`PdfUa1`, `PdfA2aUa1`, `PdfA3aUa1`).
    - Push `empty_clip_path()` on zero-size `PushClip` and `DrawImage::clip_rect`.
    - Clear `run.cmyk_color` under CSS `filter` (and pass CMYK into `StrokeWavyLine`/text decorations).
    - Fix repeating radial & conic gradients and out-of-range stop interpolation; fix uniform rounded `border-style: double`; keep sharp corners sharp on outset `box-shadow` spread.
    - Replace 4 separate state stacks in `pagedom-pdf-backend` with a single unified `Vec<(StateKind, bool)>` stack.
    - Fix `PdfDateTime::parse_iso8601` (reject `+`/`-` in digits, preserve `-00:30`, validate calendar days).
    - Fix PDF/UA edge cases: skip `start_tagged` on failed image decode, attach/guard detached `StructNode`s & cycles, avoid duplicating `/Lang`/`/E`/`/ActualText` on every MCID, fix annotation-only `Link` ordering.
  - [ ] **Document / CLI / Python / WASM / Scripts:**
    - `Document`: handle duplicate page indices safely in `slice_pages` (clone/remap `StructNodeId`s), fix 3-doc attachment dedup & `PdfStandard` promotion in `merge`, merge overlay diagnostics & `svg_disable_system_fonts` in `overlay`.
    - CLI: add `next_value` helper fixing all 10 missing-value flags & `--runs 0`/`abc`, fix `-h`/`-V` vs value args + `--` separator, enforce `--strict-warnings` in `watch`, exclude `--flamegraph` output from watch scan, allow `--diagnostics` alongside `--profile`, fix warm-median label.
    - Python: propagate exceptions from `url_fetcher` (instead of `.ok()?`), normalize `stylesheets`/`resources`/`attachments` identically across `Engine.render*` and module-level functions, fix `_resolve_base_dir` for `https://`/`FILE://`, support negative indices in `PyDocument::copy`.
    - WASM: validate `len <= isize::MAX as usize` + `catch_unwind` in `raw-abi`, clear/update `last_diagnostics` across all methods, return errors on invalid page/margin/standard codes, add `unsafe_code` lint guardrail & `[lints.clippy]` to `pagedom-wasm`/`pagedom-py`.
    - Scripts: fix `build_npm_package.py` bundler `"exports"` condition + avoid triplicating `.wasm` if feasible + safe `out_dir` check; tighten `check_release.py` version header match & include `pagedom-wasm`.
- **Acceptance Criteria:**
  - Regression tests for every category above (including `PdfA2aUa1`/`PdfA3aUa1` heading-free validation, zero-size clip, CLI arg errors, Python `Engine.render(stylesheets=[CSS(...)])`, and `raw-abi` bounds).

---

## Wave 2 — DRY Consolidation & Module Decomposition

### Step 5: Decompose `pagedom-css` & Unify Property / Unit / Counter Tables
**Goal:** Break up `cascade.rs` (3,565 prod lines), `parser.rs` (2,957), `values.rs` (2,842), `visual.rs` (2,029), `lib.rs` (1,621), and `modern.rs` (1,541) into domain-aligned submodules and eliminate CSS DRY drift.

- **Target Structure (`crates/pagedom-css/src/`):**
  - `lib.rs` (~150L facade + re-exports)
  - `style/` (`mod.rs`, `box_model.rs`, `typography.rs`, `grid_flex.rs`, `paged.rs`, `visual.rs`)
  - `values/` (`units.rs`, `calc.rs`, `color.rs`, `typography.rs`, `box_border.rs`, `flex_grid.rs`, `background.rs`, `transform.rs`, `filter.rs`, `clip_path.rs`, `gcpm.rs`, `svg.rs`)
  - `parser/` (`mod.rs`, `at_rules.rs`, `nesting.rs`, `declarations.rs`)
  - `selector/` (`ast.rs`, `parse.rs`, `match_dom.rs`)
  - `cascade/` (`mod.rs`, `index.rs`, `ua.rs`, `page.rs`, `vars.rs`, `apply.rs`)
- **DRY Cleanups:**
  - [ ] Unify `parse_property` and `is_supported_property_name` via a single property registry/macro.
  - [ ] Consolidate `url(...)` parsing (5× -> 1), angle parsing (4× -> 1), length unit parsing (3× -> 1), 4-side & 2-side shorthand helpers, predefined counter-style tables (~150 duplicate lines), and the 6× copy-pasted pseudo-element cascade loop (~270 lines).
  - [ ] Remove dead code (`MatchedDeclaration`, `resolve_color_val`, `parse_component_or_none`, stale `#[allow]`/`doc` on `parse_color_scheme`, `Option<Option<i32>>` -> `RangeBound`).
- **Acceptance Criteria:**
  - No production file in `pagedom-css` exceeds ~1,000 lines; `apply_declarations_with_registry` is split by property group; `#[allow(clippy::too_many_lines)]` count drops to near-zero.

---

### Step 6: Extract Shared Layout Foundations & Decompose `block.rs`
**Goal:** Eliminate cross-module layout duplication (`box_model` + `unpaginated` flow) and split the 5,522-line `block.rs` god file.

- **Target Structure (`crates/pagedom-layout/src/`):**
  - `box_model.rs` — unified `resolve_horizontal_box`, `resolve_block_target_height`, `collapse_margins`, `translate_fragments`, and `BoxLayerSpec` open/close/wrap helpers (replacing 4 drifted wrapper stacks & 5 width solvers).
  - `unpaginated.rs` — single unpaginated child-flow & height-measurement engine (merging `table::layout_unpaginated_children`, `taffy_layout::layout_children_cached`, `measure_block_children_height_cached`, and `block::measure_block_height`).
  - `block/` (`mod.rs`, `counters.rs`, `tree.rs` with `TreeBuildCtx<'a>`, `paginator.rs`, `flow.rs`).
- **Cleanups:**
  - [ ] Replace 10–16 argument tree-building functions (`collect_node`, `collect_inline_subtree`, `emit_pseudo_into_block`, etc.) with `TreeBuildCtx<'a>` + `PendingBlockChildren`.
  - [ ] Replace 7 telescoping `layout_document*` entrypoints in `pagedom-layout/src/lib.rs` with `LayoutOptions<'a>` (retaining thin compat shims if needed).
  - [ ] Move replaced-element unpaginated sizing/emission out of `block.rs` into `media.rs`; split `ActiveBox` bools/patch-indices cleanly.
- **Acceptance Criteria:**
  - `block.rs` split with every submodule < ~1,000 lines; `#[allow(clippy::too_many_arguments)]` and `#[allow(clippy::too_many_lines)]` eliminated across `block/`.

---

### Step 7: Decompose Remaining `pagedom-layout` Monoliths
**Goal:** Split `inline.rs` (3,479 prod lines), `table.rs` (3,612), `taffy_layout.rs` (2,583), `paged.rs` (1,398), `media.rs` (1,068), `book.rs` (668), and `hyphenation.rs` (791), and add unit test coverage to `table.rs` & `paged.rs`.

- **Target Structure:**
  - `inline/` (`mod.rs`, `extract.rs`, `postpass.rs`) — unify fast/general text prep, `push_styled_span`, and verbatim-duplicated ellipsis truncation.
  - `table/` (`grid.rs`, `sizing.rs`, `borders.rs`, `paginate.rs`) + comprehensive inline unit tests for grid occupancy, column solvers, rowspan clusters, and border conflict resolution.
  - `taffy_layout/` (`style.rs` with `TaffyNodeKind` enum, `measure.rs`, `paginate.rs`) — remove dead `_unused_radii_marker` and passthrough wrappers.
  - `paged/` (`gcpm.rs` with unified string/running policy resolver & shared display page-number helper, `margin_boxes.rs`, `links.rs`) + unit tests.
  - `media/` (`loader.rs`, `svg.rs`, `sizing.rs`); split `book.rs` into `toc.rs` + `footnotes.rs`; move `hyphenation.rs` pattern tables to `hyphenation_patterns/*.pat` via `include_str!`; share out-of-flow box sizing between `floats.rs` and `positioned.rs`.
- **Acceptance Criteria:**
  - Every `pagedom-layout` submodule is cohesive and < ~1,000 prod lines; `table.rs` and `paged.rs` have dedicated unit test suites.

---

### Step 8: Decompose `pagedom-paint` & `pagedom-pdf-backend`
**Goal:** Break the two single-file crate monoliths (`1,918` and `3,064` prod lines) into clean domain modules and expand unit test coverage.

- **Target Structure:**
  - `crates/pagedom-paint/src/`: `lib.rs`, `display_list.rs` (with `DrawCommand::tag_mut()`), `geometry.rs`, `borders.rs` (unified `Axis` H/V border emitter), `shadows.rs` (shared Gaussian blur-shell loop), `backgrounds.rs`, `text.rs`, `prepress.rs`, `filter.rs`.
  - `crates/pagedom-pdf-backend/src/`: `lib.rs`, `config.rs` (`FromStr`/`Display` on `PdfStandard`/`AttachmentRelationship`, remove duplicate `PdfDocumentMetadata.title`, distinct `PdfError::InvalidAttachment`), `render.rs` (shared `draw_tagged_path` + single raster arm), `paths.rs`, `fonts.rs`, `media.rs`, `tagging.rs`, `outline.rs`, `hash.rs` (single canonical FNV-1a 64/128 module).
- **Acceptance Criteria:**
  - `emit_pdf_with_metadata` (currently 931 lines) decomposed into clean per-phase helpers; all 8 `#[allow(clippy::too_many_lines / too_many_arguments)]` suppressions removed; expanded unit tests in both crates.

---

### Step 9: Clean Up `pagedom`, `pagedom-cli`, `pagedom-py`, `pagedom-wasm` & Tooling
**Goal:** Unify facade/binding pipelines, eliminate the 17× Python option copy-paste, and bring `pagedom-py`/`pagedom-wasm`/CLI up to full parity and modularity.

- **Target Structure & Tasks:**
  - `crates/pagedom/src/`: `lib.rs` (re-export `Pt`, single internal `render_pipeline` core), `options.rs`, `assets.rs`, `metadata.rs`, `document.rs` (using `DrawCommand::tag_mut()` & shared SVG font dedup), `profile.rs`; move 1,029 lines of inline tests from `lib.rs` to `crates/pagedom/tests/end_to_end.rs`.
  - `crates/pagedom-cli/src/`: `main.rs`, `cli.rs` (grouped `WatchConfig`/`ProfileConfig`/`DiagnosticConfig`, removing `struct_excessive_bools`), `watch.rs`, `io.rs` (optional multi-file batch mode via `Engine::render_batch`).
  - `crates/pagedom-py/src/`: `lib.rs`, `options.rs` (`#[derive(FromPyObject)]` / kwargs struct eliminating all 9× `too_many_arguments`), `types.rs`; deduplicate kwargs & add missing `Engine` parity (`system_fonts`, `xmp_metadata`, `default_page`, `authors`/`keywords`/`creator`/`text_direction`, `merge_htmls`) in `python/pagedom/__init__.py`.
  - `crates/pagedom-wasm/src/`: `lib.rs`, `core.rs`, `js.rs`, `raw_abi.rs`; remove direct `pagedom-css` dependency in favor of `pagedom::Pt`; close WASM API parity gaps (`setXmpMetadata`, `authors`/`keywords`/`creator`, `WasmDocument` metadata/bookmarks).
- **Acceptance Criteria:**
  - `cargo test --offline`, `cargo clippy --workspace --all-targets`, `cargo fmt --check`, `wasm32-unknown-unknown` build, pytest suite, and `python scripts/check_release.py` all pass with zero warnings.
