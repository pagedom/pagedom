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

- [x] **Step P0:** Capture baseline numbers & add targeted performance stress fixtures
- [x] **Step P1:** CSS cascade indexing (`by_id`/`by_class`), `@property` fast path & `OwnedOrRef` boxing
- [x] **Step P2:** `ComputedStyle` slimming (~1.5–2 KB → 328B) & `Arc<ComputedStyle>` sharing into layout
- [x] **Step P3:** Layout `O(N^2)` elimination & move-instead-of-clone hot paths
- [x] **Step P4:** Redundant layout, shaping, font-discovery & media-decode pass elimination
- [x] **Step P5:** Paint `DrawCommand` slimming (~280B → 64B) & PDF backend caching/zero-copy
- [x] **Step P6:** `Document`, Facade, WASM & Python zero-copy and caching wins

---

## Step P0: Baseline Capture & Targeted Stress Fixtures
**Goal:** Establish repeatable before/after numbers for the exact bottlenecks targeted in Steps P1–P6 so every optimization is proven by data.

- **Files:** `benchmarks/bench.py`, `benchmarks/stress/generate.py`, `crates/pagedom/examples/perf_overlay.rs`, `crates/pagedom-wasm/examples/perf_wasm.rs`
- **Tasks:**
  - [x] Run `python benchmarks/bench.py --engine pagedom --check-determinism` and `pagedom-cli --profile --runs 10` on the existing corpus and record median stage timings (`dom`, `css`, `layout`, `paint`, `pdf`) and peak RSS.
  - [x] Add (or script-generate) 5 targeted micro-benchmarks covering the worst-case patterns found in the review:
    1. **Utility-CSS heavy** (`benchmarks/stress/01_utility_css.html` — 1,700+ `.class` rules, 4,179 DOM nodes, `@property` active) → measures **P1 & P2**.
    2. **Large paginated table** (`benchmarks/stress/02_large_table.html` — 600 rows × 10 cols, repeating `<thead>`/`<tfoot>`, cell links) → measures **P2 & P3**.
    3. **Repeated-image & tiled-background report** (`benchmarks/stress/03_repeated_images_tiled.html` — 20 pages, shared header logo + tiled CSS `background-image`) → measures **P4 & P5**.
    4. **Inline-SVG + custom `@font-face` report** (`benchmarks/stress/04_svg_fontface_report.html` — 20 inline SVGs + registered custom `@font-face` aliases) → measures **P4 & P5**.
    5. **Repeated WASM / `Document::overlay` workload** (`crates/pagedom-wasm/examples/perf_wasm.rs` — 50 renders reusing `CoreWasmEngine` with 5 MiB registered resources; `crates/pagedom/examples/perf_overlay.rs` — 50-page watermark overlay) → measures **P6**.
- **Acceptance Criteria:**
  - Baseline table recorded so every subsequent step logs concrete `before -> after` deltas.

### Step P0 Baseline (`v0.8.0`, Windows `x86_64`, `--release`)

Reproduce:
```powershell
python benchmarks/bench.py --engine pagedom --suite corpus --runs 10 --check-determinism --profile
python benchmarks/bench.py --engine pagedom --suite stress --runs 10 --check-determinism --profile
python benchmarks/bench.py --engine pagedom --suite all --runs 2 --check-determinism --pdf-ua
cargo run --release -p pagedom --example perf_overlay
cargo run --release --manifest-path crates/pagedom-wasm/Cargo.toml --no-default-features --example perf_wasm
```

#### Corpus Baseline (`--runs 10 --profile`)

| Document | Warm Med (ms) | DOM (ms) | CSS Parse | CSS Cascade | Layout | Paint | PDF | Peak RSS (MiB) | Nodes | Pages | Bytes | SHA-256 (12) |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `01_invoice.html` | 6.33 | 0.15 | 0.07 | 0.18 | 1.39 | 0.01 | 4.42 | 15.0 | 147 | 1 | 31,992 | `cee8d2b881ff` |
| `02_financial_report.html` | 427.50 | 30.35 | 0.81 | 58.40 | 165.45 | 4.89 | 137.10 | 288.0 | 36,449 | 114 | 396,309 | `37445fc356b0` |
| `03_resume_flex.html` | 12.76 | 0.24 | 0.17 | 0.24 | 3.58 | 0.03 | 9.89 | 14.2 | 109 | 1 | 51,315 | `7319ac6a8875` |
| `04_contract_paged.html` | 7.23 | 0.08 | 0.06 | 0.11 | 2.45 | 0.02 | 3.92 | 12.5 | 59 | 1 | 39,284 | `2670c40b5382` |
| `05_styled_svg_report.html` | 23.70 | 0.14 | 0.07 | 0.16 | 1.13 | 0.01 | 20.52 | 15.4 | 81 | 1 | 42,014 | `e1c5cd420bdc` |

#### Targeted Stress Suite Baseline (`--runs 10 --profile`)

| Document | Target Steps | Warm Med (ms) | DOM (ms) | CSS Parse | CSS Cascade | Layout | Paint | PDF | Peak RSS (MiB) | Nodes | Pages | Bytes | SHA-256 (12) |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `01_utility_css.html` | P1, P2 | 263.83 | 7.30 | 5.25 | 57.35 | 115.31 | 0.75 | 33.41 | 43.1 | 4,179 | 18 | 202,160 | `89d42694d56e` |
| `02_large_table.html` | P2, P3 | 206.64 | 22.12 | 0.42 | 29.91 | 67.46 | 2.22 | 89.84 | 150.5 | 15,079 | 23 | 356,241 | `a982fa0cdaa2` |
| `03_repeated_images_tiled.html` | P4, P5 | 245.79 | 1.80 | 0.15 | 1.80 | 85.93 | 1.32 | 154.34 | 30.8 | 939 | 20 | 193,362 | `0b15d9217fbc` |
| `04_svg_fontface_report.html` | P4, P5 | 882.42 | 4.68 | 0.12 | 1.86 | 4.52 | 0.14 | 832.70 | 27.8 | 1,519 | 6 | 75,191 | `7785760df4e7` |

#### P6 Micro-Benchmarks Baseline

| Workload | Metric | Baseline | Peak RSS (MiB) | Bytes | FNV-1a 64 |
| :--- | :--- | ---: | ---: | ---: | :--- |
| `perf_overlay` (50-page watermark, 10 runs) | `overlay()` median / `overlay()+to_pdf()` median | 0.717 ms / 10.554 ms | 26.6 | 134,967 | `8c69f9f07778d0c6` |
| `perf_wasm` (50 renders, 5 MiB resources) | 50-render total / per-render median | 365.89 ms / 7.204 ms | 21.5 | 28,968 | `5a20939b7ecdeeb5` |

All 13 HTML documents (5 corpus + 4 stress + 4 templates) verified byte-for-byte deterministic under both Standard and `--pdf-ua` modes.

---

## Step P1: CSS Cascade Indexing, `@property` Fast Path & `OwnedOrRef` Boxing
**Goal:** Eliminate `O(nodes × rules)` cascade scans on modern utility stylesheets, stop cloning custom-property `HashMap`s on every node, and shrink `OrderedDecl` by ~4×.

- **Files:** `crates/pagedom-css/src/cascade.rs`, `parser.rs`, `selector.rs`, `vars.rs`, `counter_style.rs`
- **Tasks:**
  - [x] **Add `by_id` and `by_class` buckets to `BucketSet`** (`cascade.rs:88-110`, `selector.rs:573-576`):
    - Index each selector under its rightmost compound selector's `#id` first, else first `.class`, else `tag`, else `universal`.
    - On lookup in `collect_sheet`, probe `by_id` (for `el.id()`), `by_class` (for each token in `el.classes()`), `by_tag`, and `universal`, deduplicating rule matches without linear `.iter_mut().find()` scans (`cascade.rs:1756`).
  - [x] **Fix dead `@property` fast path** (`cascade.rs:623-627`, `L2129-2144`):
    - When `!has_custom`, avoid `parent_vars.clone()` and full `PropertyRegistry` iteration per element by reusing `inherit_vars_with_registry` (once non-inheriting properties hold initial values, share `Arc<HashMap<...>>` with zero clones).
  - [x] **Shrink `Property` & `OwnedOrRef<'a>`** (`parser.rs:210-462`, `cascade.rs:1636-1653`):
    - Box large `Property` variants (`RawBackgroundShorthand`, `RawClipPath`, `MarginBoxLengths`, `BoxLengths`, `BorderRadiusLengths`, `BorderShorthand`).
    - Change `OwnedOrRef::Owned(Property)` to `OwnedOrRef::Owned(Box<Property>)` so `size_of::<OwnedOrRef>()` drops from ~200B to 16B and `matched.sort_by_key` (`cascade.rs:1718`) swaps tiny elements.
  - [x] **Cut per-element overhead in selector & declaration passes:**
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

### Step P1 Results (Windows `x86_64`, `--release`, `--runs 10 --profile`)

| Document | CSS Parse (P0 → P1) | CSS Cascade (P0 → P1) | Cascade Delta | Warm Med (P0 → P1) | Peak RSS (P0 → P1) | SHA-256 Match |
| :--- | ---: | ---: | ---: | ---: | ---: | :---: |
| `01_utility_css.html` | 5.25 → 2.29 ms | 57.35 → 5.38 ms | **10.66× faster** (`-90.6%`) | 263.83 → 100.06 ms | 43.1 → 41.0 MiB | exact (`89d42694d56e`) |
| `02_large_table.html` | 0.42 → 0.22 ms | 29.91 → 20.46 ms | **1.46× faster** (`-31.6%`) | 206.64 → 154.96 ms | 150.5 → 149.3 MiB | exact (`a982fa0cdaa2`) |
| `02_financial_report.html` | 0.81 → 0.62 ms | 58.40 → 44.18 ms | **1.32× faster** (`-24.3%`) | 427.50 → 325.78 ms | 288.0 → 283.9 MiB | exact (`37445fc356b0`) |
| `03_repeated_images_tiled.html` | 0.15 → 0.10 ms | 1.80 → 0.88 ms | **2.05× faster** (`-51.1%`) | 245.79 → 167.88 ms | 30.8 → 30.2 MiB | exact (`0b15d9217fbc`) |
| `04_svg_fontface_report.html` | 0.12 → 0.13 ms | 1.86 → 1.32 ms | **1.41× faster** (`-29.0%`) | 882.42 → 583.70 ms | 27.8 → 26.9 MiB | exact (`7785760df4e7`) |

- `size_of::<OwnedOrRef<'_>>() == 16` (`<= 24`), `size_of::<Property>() <= 80`; all 13 corpus/stress/template PDFs verified byte-for-byte deterministic under Standard and `--pdf-ua`.

---

## Step P2: `ComputedStyle` Slimming & `Arc<ComputedStyle>` Sharing
**Goal:** Shrink `ComputedStyle` from ~1.5–2 KB (147 fields, 18+ inline `Vec`s, 7 `String`s) to ~250B and stop cloning full styles 4× per `<td>` across `pagedom-layout`.

- **Files:** `crates/pagedom-css/src/lib.rs`, `cascade.rs`, and `crates/pagedom-layout/src/` (`block.rs`, `inline.rs`, `table.rs`, `taffy_layout.rs`, `forms.rs`, `paged.rs`, `floats.rs`, `positioned.rs`)
- **Tasks:**
  - [x] **Factor rare / domain-specific fields out of `ComputedStyle` (`pagedom-css/src/lib.rs:1246-1399`) behind `Option<Box<_>>` or `Arc<_>`:**
    - `GridStyle` (template columns/rows/areas, placement, auto-flow)
    - `MulticolStyle` (column count/width/gap/rule/fill/span)
    - `CmykStyle` (7× `Option<CmykColor>` = 168B alone)
    - `EffectsStyle` (`box_shadows`, `text_shadows`, `transform`, `translate`/`scale`/`rotate`, `filter`, `clip_path`, `mix_blend_mode`, `outline`)
    - `PagedStyle` (`page`, `string_set`, `bookmark_*`, `counter_reset/increment/set`, `content`, `running`, `footnote`)
    - `SvgStyle` (`fill`, `stroke`, `stroke_width`, etc.)
    - Pack boolean flags (`margin_*_auto` × 4, `dir_auto`) into a compact bitflags byte.
  - [x] **Eliminate double-construction in `resolve_styles_inner` (`cascade.rs:565, 613, 1547-1595`):**
    - Replace `vec![ComputedStyle::default(); doc.len()]` with `Vec::with_capacity(doc.len())` / `Option` slots, and share immutable inherited sub-structs (e.g., `font_family`, `font_feature_settings`, `font_variation_settings`, `lang`) via `Arc` so `inherit_from` does cheap `Arc::clone`s instead of heap-cloning 8 `Vec`/`String`s per node.
    - Store `Arc<ComputedStyle>` in `StyleTree` (allowing `NodeData::Text` nodes to share their parent's `Arc` directly with zero allocation!).
  - [x] **Share `Arc<ComputedStyle>` in `pagedom-layout`:**
    - Store `Arc<ComputedStyle>` on `BlockNode`, `BlockChild::Inline`, `InlineItem::Text`, `TableCell`, `TableRow`, `TableSection`, and `FlexGridNode`.
    - Use `Arc::make_mut` only for the rare mutated elements (`<hr>`, `<fieldset>`, form widgets, HTML `width` attr overrides).
- **Expected Impact:** 5–8× lower style memory footprint; eliminates hundreds of thousands of heap clones during tree building on large tables/documents.
- **Acceptance Criteria:**
  - Unit test asserting `size_of::<ComputedStyle>() <= 384` (target ~256B).
  - Large-table & financial-report benchmarks show lower peak RSS and faster tree-build/cascade stages; byte-for-byte PDF output unchanged.

### Step P2 Results (Windows `x86_64`, `--release`, `--runs 10 --profile`)

| Document | CSS Cascade (P1 → P2) | Cascade Delta | Layout (P0 → P2) | Warm Med (P1 → P2) | Peak RSS (P1 → P2) | RSS Delta | SHA-256 Match |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| `02_financial_report.html` | 44.18 → 21.74 ms | **2.03× faster** (`-50.8%`) | 165.45 → 98.08 ms (`-40.7%`) | 325.78 → 324.96 ms | 283.9 → 152.8 MiB | **-131.1 MiB** (`-46.2%`) | exact (`37445fc356b0`) |
| `02_large_table.html` | 20.46 → 9.40 ms | **2.18× faster** (`-54.1%`) | 67.46 → 42.49 ms (`-37.0%`) | 154.96 → 126.39 ms | 149.3 → 88.7 MiB | **-60.6 MiB** (`-40.6%`) | exact (`a982fa0cdaa2`) |
| `01_utility_css.html` | 5.38 → 3.32 ms | **1.62× faster** (`-38.3%`) | 115.31 → 61.38 ms (`-46.8%`) | 100.06 → 112.17 ms | 41.0 → 32.1 MiB | **-8.9 MiB** (`-21.7%`) | exact (`89d42694d56e`) |
| `03_repeated_images_tiled.html` | 0.88 → 1.03 ms | +0.15 ms | 85.93 → 68.12 ms (`-20.7%`) | 167.88 → 207.00 ms | 30.2 → 28.4 MiB | **-1.8 MiB** (`-6.0%`) | exact (`0b15d9217fbc`) |
| `04_svg_fontface_report.html` | 1.32 → 0.68 ms | **1.94× faster** (`-48.5%`) | 4.52 → 3.91 ms (`-13.5%`) | 583.70 → 877.82 ms | 26.9 → 25.1 MiB | **-1.8 MiB** (`-6.7%`) | exact (`7785760df4e7`) |

- `size_of::<ComputedStyle>() == 328` bytes (`<= 384` budget, ~5.5× smaller than pre-P2 ~1.8 KB) while keeping hot box-model fields (`margin`, `padding`, `borders`, `border_radius`, `text_decoration`) inline; `NodeData::Text` and non-element nodes share their parent's `Arc<ComputedStyle>` with zero allocation.
- All 13 corpus, stress, and template PDFs verified byte-for-byte deterministic under both Standard (exact SHA-256 match vs Step P0/P1) and `--pdf-ua`.

---

## Step P3: Layout `O(N^2)` Elimination & Zero-Clone Moves
**Goal:** Remove quadratic loops in table/paged/multicol/inline layout and eliminate unnecessary deep clones of fragments, glyph runs, and subtrees.

- **Files:** `crates/pagedom-layout/src/table.rs`, `block.rs`, `inline.rs`, `taffy_layout.rs`, `paged.rs`, `multicol.rs`, `floats.rs`, `positioned.rs`
- **Tasks:**
  - [x] **Eliminate `O(N^2)` scans:**
    - `table.rs:2891, 2906-2909` (`emit_table_slice`): replace `emitted_cells.contains(&ident)` linear scan with O(1) comparison against the previous slice row `(sr - 1, c)` (zero allocations).
    - `paged.rs:1338-1350`: bucket `explicit_links` by `page_idx` once (O(pages + links) instead of O(pages × links)).
    - `multicol.rs:458-496`: bucket `explicit_links`, `anchors`, and `bookmarks` by `vp_idx` once.
    - `inline.rs:691-725`: replace linear `.iter().position()` in `push_link`/`push_dec`/`push_shadows` with O(1) lookup (e.g. compare last entry / small map when len > threshold).
  - [x] **Move instead of deep-clone:**
    - `table.rs:3012-3020, 3490-3497`: move single-use `Body` cell fragments out of `laid.body` via `std::mem::take` (cloning only repeating `Header`/`Footer` sections), eliminating both the clone AND the parallel drop pass.
    - `block.rs:4576` (`place_lines`): take owned `ShapedLine`s instead of cloning `line.runs` on every text line in the document.
    - `taffy_layout.rs:1824-1859`, `floats.rs:316-355`, `positioned.rs:258-298`: pass a tiny `BoxOverride` (zeroed margins + explicit width) instead of deep-cloning entire `BlockNode`/`TableNode`/`FlexGridNode`/`ReplacedNode` subtrees.
    - `positioned.rs:416-426`: avoid cloning `block.children` into `normal_children` when no `position: absolute`/`fixed` child exists.
- **Expected Impact:** Eliminates superlinear blowups on large tables/multi-column/link-heavy docs and removes the bulk of layout fragment cloning.
- **Acceptance Criteria:**
  - Large-table benchmark confirms linear scaling and reduced allocations; determinism check passes.

### Step P3 Results (Windows `x86_64`, `--release`, `--runs 10 --profile`)

| Document | Layout (P2 → P3) | Layout Delta (vs P2 / P0) | Warm Med (P2 → P3) | Peak RSS (P2 → P3) | SHA-256 Match |
| :--- | ---: | ---: | ---: | ---: | :---: |
| `02_large_table.html` | 42.49 → 26.21 ms | **1.62× faster** (`-38.3%` / `-61.1%` vs P0) | 126.39 → 108.25 ms (`-14.4%`) | 88.7 → 86.7 MiB | exact (`a982fa0cdaa2`) |
| `02_financial_report.html` | 98.08 → 77.47 ms | **1.27× faster** (`-21.0%` / `-53.2%` vs P0) | 324.96 → 237.35 ms (`-27.0%`) | 152.8 → 153.0 MiB | exact (`37445fc356b0`) |
| `01_utility_css.html` | 61.38 → 59.57 ms | **-2.9%** (`-48.3%` vs P0) | 112.17 → 91.03 ms (`-18.8%`) | 32.1 → 31.7 MiB | exact (`89d42694d56e`) |
| `03_repeated_images_tiled.html` | 68.12 → 40.53 ms | **1.68× faster** (`-40.5%` / `-52.8%` vs P0) | 207.00 → 167.50 ms (`-19.1%`) | 28.4 → 28.2 MiB | exact (`0b15d9217fbc`) |
| `04_svg_fontface_report.html` | 3.91 → 3.94 ms | +0.03 ms (`-12.8%` vs P0) | 877.82 → 609.09 ms | 25.1 → 25.4 MiB | exact (`7785760df4e7`) |

- All 13 corpus, stress, and template PDFs verified byte-for-byte deterministic under both Standard (exact SHA-256 match vs Step P0/P1/P2) and `--pdf-ua`.

---

## Step P4: Redundant Layout, Shaping, Font & Media Pass Elimination
**Goal:** Stop doing the same work 2–12× per element (re-shaping, re-decoding images, rescanning OS fonts, re-laying out tables/fixed boxes/margin boxes).

- **Files:** `crates/pagedom-layout/src/lib.rs`, `block.rs`, `inline.rs`, `table.rs`, `taffy_layout.rs`, `paged.rs`, `positioned.rs`, `multicol.rs`, `media.rs`, `hyphenation.rs`, `accessibility.rs`
- **Tasks:**
  - [x] **Font & Media caching:**
    - `lib.rs:317-335` (`FontContext::isolated_copy`): clone the base font registry / share pre-discovered OS font index instead of calling `make_parley_font_context` (OS font scan + 10 fallback script prewarms) on every document with `@font-face`.
    - `lib.rs:258-277, 909-910`: store `Arc<[u8]>` alongside `Blob<u8>` at font registration time so `custom_font_bytes` / `custom_font_aliases` are O(1) `Arc::clone`s (or computed lazily only when SVGs exist).
    - `media.rs:499-618`: add a per-document decoded-image cache (`HashMap<String, Option<(ImageSource, Pt, Pt)>>`) sharing `Arc<Vec<u8>>` so repeated `<img>` / `background-image: url(...)` logos/icons are read and header-decoded once.
  - [x] **Eliminate redundant layout & shaping passes:**
    - `taffy_layout.rs:1530-1567`: reuse `measure_session` for `inline-flex`/`inline-grid` instead of dropping it and creating an empty `TaffySession::new()`.
    - `taffy_layout.rs:761, 1104, 2147`: cache `layout_unpaginated_table` output in `TaffySession` between Taffy measure and emit phases.
    - `block.rs:4228-4292`: avoid laying out every footnote twice when `footnote_counter_reset.is_some()`.
    - `lib.rs:1040-1047`: break immediately on `converged` in `resolve_container_queries_in_layout` instead of running one extra `resolve_with_container_sizes`.
    - `positioned.rs:531-560`: cache laid-out `position: fixed` fragments keyed by `PageStyle` content box geometry instead of re-shaping from scratch on every page.
    - `paged.rs:530-531`: wrap `PageMarginJob`'s `entry_strings` and `entry_running` in `Arc` (using `Arc::make_mut` only on pages with events); avoid `page.fragments.insert(0, ...)` shifting (`paged.rs:374-397`) by prepending once or keeping a background prefix.
    - `inline.rs:2254-2344`: cache `font_covers_text` / `resolve_special_glyph` / `resolve_ellipsis_glyph` results per `(font_family, font_size, weight, style)` instead of building a throwaway `parley::Layout` per list item/hyphenated block.
    - `block.rs:253-265`: index `id -> text` lazily once instead of `O(N)` full DOM scan per `target-text()`.
    - `block.rs:2913, 4587-4741`: memoize lookahead first-paragraph / `measure_min_start_height` shaping across nested `div > div > div > p` wrappers so the first paragraph isn't shaped `O(depth)` times.
  - [x] **Micro-allocation cleanup:**
    - `hyphenation.rs:239-351, 438, 453-459`: use stack buffers for words `<= 62` chars (cutting 5 heap `Vec` allocs per word), remove redundant `is_unbreakable_token` (5 extra scans already covered by `is_word_letter`), precompute `last_letter_idx` (O(n) instead of O(n²)), return `Cow<'_, str>` from `strip_soft_hyphens`.
    - `accessibility.rs:220, 405-558`: limit `extract_document_metadata` to `<html>`/`<head>` (don't scan full `<body>`), borrow `active_lang: Option<&str>`, and use `eq_ignore_ascii_case` instead of allocating `el.tag.to_ascii_lowercase()` per element.
- **Expected Impact:** Dramatic speedups on repeated-logo reports, `@font-face` docs, flex/grid/table hybrids, and hyphenated long-form books.
- **Acceptance Criteria:**
  - Repeated-image and inline-SVG/`@font-face` benchmarks show major layout & font-stage speedups; determinism check passes.

### Step P4 Results (Windows `x86_64`, `--release`, `--runs 10 --profile`)

| Document | Layout (P3 → P4) | Layout Delta (vs P3 / P0) | Warm Med (P3 → P4) | Peak RSS (P3 → P4) | SHA-256 Match |
| :--- | ---: | ---: | ---: | ---: | :---: |
| `03_repeated_images_tiled.html` | 40.53 → 9.04 ms | **4.48× faster** (`-77.7%` / `-89.5%` vs P0) | 167.50 → 142.04 ms (`-15.2%`) | 28.2 → 24.8 MiB (`-12.1%`) | exact (`0b15d9217fbc`) |
| `04_svg_fontface_report.html` | 3.94 → 2.86 ms | **1.38× faster** (`-27.4%` / `-36.7%` vs P0) | 609.09 → 606.58 ms | 25.4 → 21.6 MiB (`-15.0%`) | exact (`7785760df4e7`) |
| `01_utility_css.html` | 59.57 → 49.34 ms | **1.21× faster** (`-17.2%` / `-57.2%` vs P0) | 91.03 → 84.29 ms (`-7.4%`) | 31.7 → 32.2 MiB | exact (`89d42694d56e`) |
| `02_financial_report.html` | 77.47 → 69.20 ms | **1.12× faster** (`-10.7%` / `-58.2%` vs P0) | 237.35 → 262.02 ms | 153.0 → 152.8 MiB | exact (`37445fc356b0`) |
| `02_large_table.html` | 26.21 → 29.77 ms | `-55.9%` vs P0 | 108.25 → 105.35 ms (`-2.7%`) | 86.7 → 88.9 MiB | exact (`a982fa0cdaa2`) |
| `03_resume_flex.html` | 3.58 (P0) → 2.15 ms | **1.67× faster** (`-39.9%` vs P0) | 12.76 (P0) → 8.69 ms (`-31.9%`) | 14.2 → 13.9 MiB | exact (`7319ac6a8875`) |

- All 13 corpus, stress, and template PDFs verified byte-for-byte deterministic under both Standard (exact SHA-256 match vs Steps P0–P3) and `--pdf-ua`. Remaining time on `03_repeated_images_tiled.html` (`129.69 ms` PDF) and `04_svg_fontface_report.html` (`595.19 ms` PDF) is now isolated cleanly to the PDF backend targeted in Step P5.

---

## Step P5: Paint `DrawCommand` Slimming & PDF Backend Hot-Path Optimization
**Goal:** Shrink `DrawCommand` by >3×, eliminate per-tile 128-bit FNV-1a image re-hashing, stop rescanning OS fonts on inline SVGs, and cut per-glyph-run allocations in PDF emission.

- **Files:** `crates/pagedom-paint/src/lib.rs`, `crates/pagedom-pdf-backend/src/lib.rs`
- **Tasks:**
  - [x] **Slim `DrawCommand` (`pagedom-paint/src/lib.rs:25-152, L373, L608-661`):**
    - Introduce `PaintedGlyphRun` omitting layout-only fields (`x_offset`, `baseline_offset`, `advance`, `decorations`, `visible`, `text_shadows`, `link_href`, `struct_node`, `link_struct_node`) and sharing `Arc<GlyphRunData>` (`font`, `text`, `glyphs`) across the 9 blurred `text-shadow` passes.
    - Box large variants (`FillLinearGradient`, `FillRadialGradient`, `FillConicGradient`, `FillRoundedRing`, `PushClipPath`'s `ClipPath`, optional `DrawImage::clip_rect`, and optional `cmyk` overrides), shrinking `DrawCommand` to 64B (1 cache line) with `PaintedGlyphRun` inline at 24B.
    - Replace imperative `SetActiveCmyk` commands with self-contained color payloads on color-bearing commands (also reduces total command count).
  - [x] **O(1) image/SVG cache key fast path (`pagedom-pdf-backend/src/lib.rs:1325-1386, 2312-2357`):**
    - Add a `HashMap<(ImageCacheKind, usize), ImageCacheKey>` / `HashMap<usize, SvgCacheKey>` keyed by `Arc::as_ptr(bytes) as usize` (matching `blob_hashes` for fonts) so tiled `background-image`s (up to 65,536 tiles) and multi-page logos hash each `Arc<Vec<u8>>` buffer **once** instead of per draw, while preserving content-hash deduplication and full determinism.
  - [x] **Fix `resolve_svg_fontdb` (`pagedom-pdf-backend/src/lib.rs:2390-2476`):**
    - Clone `shared_svg_fontdb()` instead of calling `db.load_system_fonts()` from scratch on every document when `metadata.svg_fonts` is non-empty, and promote the core generic system families (`sans-serif`, `serif`, `monospace`) in `shared_svg_fontdb()` to in-memory `Source::Binary` once per process so `usvg` text layout/flattening never invokes thousands of per-glyph `File::open` + `mmap` syscalls.
    - Pass `Arc<[u8]>` zero-copy instead of `Arc::new(blob.to_vec())`.
    - Return `&ResolvedSvgFontDb` instead of cloning `aliases: Vec<(String, String)>` on every `DrawImage(Svg)`.
  - [x] **Cut PDF emission hot-loop allocations & add optional parallel pre-decode:**
    - Reuse a document-scoped `glyph_buf: Vec<PdfGlyph<'_>>` across `DrawGlyphRun` calls (`L1220-1227`) and avoid `Vec` allocation on variable-font cache lookup (`L2268-2276`) via stack-allocated `FontVariationsKey::Inline` (up to 4 axes).
    - Store `PdfAttachment::data` as `Arc<[u8]>` to avoid full-buffer clone at `L1632`.
    - Under an optional `parallel` feature in `pagedom-pdf-backend` (wired into `pagedom/parallel`), collect unique image/SVG keys across pages and pre-decode `KrillaImage::from_*` / `usvg::Tree::from_data` in parallel via Rayon before the sequential `krilla::Document` emission loop (100% deterministic).
- **Expected Impact:** >3× smaller display lists, massive speedup on tiled backgrounds & SVG-heavy docs, lower peak RSS during PDF serialization.
- **Acceptance Criteria:**
  - Unit test asserting `size_of::<DrawCommand>() <= 96` (tightened to `<= 64`, `PaintedGlyphRun <= 24`).
  - Tiled-image and inline-SVG benchmarks show large paint/PDF speedups; determinism check passes.

### Step P5 Results (Windows `x86_64`, `--release`, `--runs 10 --profile`)

| Document | Paint (P0 → P5) | PDF (P0 → P5) | PDF Delta (vs P4 / P0) | Warm Med (P4 → P5) | Peak RSS (P4 → P5) | SHA-256 Match |
| :--- | ---: | ---: | ---: | ---: | ---: | :---: |
| `04_svg_fontface_report.html` | 0.14 → 0.11 ms (`-21.4%`) | 832.70 → 22.52 ms | **26.4× faster** (`-96.2%` vs P4 `595.19 ms` / **37.0×**, `-97.3%` vs P0) | 606.58 → 33.82 ms (**17.9× faster**) | 21.6 → 36.8 MiB* | exact (`7785760df4e7`) |
| `03_repeated_images_tiled.html` | 1.32 → 0.55 ms (`-58.3%`) | 154.34 → 30.68 ms | **4.23× faster** (`-76.3%` vs P4 `129.69 ms` / **5.03×**, `-80.1%` vs P0) | 142.04 → 42.89 ms (**3.31× faster**) | 24.8 → 21.1 MiB (`-14.9%`) | exact (`0b15d9217fbc`) |
| `05_styled_svg_report.html` | 0.01 → 0.00 ms | 20.52 → 4.25 ms | **4.83× faster** (`-79.3%` vs P0) | 23.70 (P0) → 5.54 ms (**4.28× faster**) | 15.4 (P0) → 26.2 MiB* | exact (`e1c5cd420bdc`) |
| `02_financial_report.html` | 4.89 → 3.36 ms (`-31.3%`) | 137.10 → 91.11 ms | **1.50× faster** (`-33.5%` vs P0) | 262.02 → 232.65 ms (`-11.2%`) | 152.8 → 152.9 MiB | exact (`37445fc356b0`) |
| `02_large_table.html` | 2.22 → 1.23 ms (`-44.6%`) | 89.84 → 51.98 ms | **1.73× faster** (`-42.1%` vs P0) | 105.35 → 111.42 ms (`-46.1%` vs P0) | 88.9 → 88.0 MiB | exact (`a982fa0cdaa2`) |
| `01_utility_css.html` | 0.75 → 0.42 ms (`-44.0%`) | 33.41 → 23.71 ms | **1.41× faster** (`-29.0%` vs P0) | 84.29 → 92.73 ms (`-64.9%` vs P0) | 32.2 → 32.6 MiB | exact (`89d42694d56e`) |

- `size_of::<DrawCommand>() <= 64` bytes (down from ~280B, **>4.3× smaller**, fitting in a single 64-byte cache line) and `size_of::<PaintedGlyphRun>() <= 24` bytes; blurred `text-shadow` passes share 1 `Arc<GlyphRunData>` with zero deep clones.
- `*` One-time per-process RSS increase of ~11–15 MiB on SVG documents reflects in-memory caching of the OS generic system font files (`sans-serif`, `serif`, `monospace`) in `shared_svg_fontdb()`, eliminating ~10,000 per-glyph `File::open` + `mmap` syscalls during `usvg` text layout/flattening.
- All 13 corpus, stress, and template PDFs verified byte-for-byte deterministic under both Standard (exact SHA-256 match vs Steps P0–P4) and `--pdf-ua`.

---

## Step P6: `Document`, Facade, WASM & Python Zero-Copy & Caching Wins
**Goal:** Eliminate redundant full-buffer clones across `Engine`, `Document`, WASM linear memory, and Python FFI.

- **Files:** `crates/pagedom/src/lib.rs`, `crates/pagedom/src/document.rs`, `crates/pagedom-layout/src/lib.rs`, `crates/pagedom-layout/src/block.rs`, `crates/pagedom-layout/src/table.rs`, `crates/pagedom-wasm/src/lib.rs`, `crates/pagedom-py/src/lib.rs`, `python/pagedom/__init__.py`, `crates/pagedom-cli/src/main.rs`
- **Tasks:**
  - [x] **WASM zero-copy resources & peak-memory reduction (`pagedom-wasm/src/lib.rs:67-74, 228-230`):**
    - Store `resources: Arc<MemoryResourceLoader>` in `CoreWasmEngine`, mutating via `Arc::make_mut` on `register_resource` and passing `Arc::clone` in `effective_options()` (O(1) instead of deep-cloning every registered image/font/CSS on every render).
    - Add consuming `WasmRenderResult::takePdf()` (moving `self.pdf` out via `std::mem::take`) so edge workers under 128 MB RAM don't double peak memory on `.pdf` access.
  - [x] **`Document` zero-copy fixes (`crates/pagedom/src/document.rs:451, 541-587`):**
    - Fix `Document::overlay` double-cloning of `base_dl.commands` (`L568` + `L584`) and pre-rewrite the `ov_len` unique overlay pages once before the page loop.
    - Store indices into `merged_attachments` in `Document::merge`'s dedup map instead of cloning up to 64 MiB `att.data`.
  - [x] **Facade fast paths (`crates/pagedom/src/lib.rs:342-442`):**
    - Avoid building and discarding `Document`/`PageInfo`/`fragment_bounds` in `render_html_with_diagnostics` and `PagedomEngine::renderHtml`/`renderHtmlWithCss`; take ownership of `diagnostics` instead of cloning.
    - Route `Engine::render_html_with` through a unified internal pipeline that skips `Instant::now()` / `Stopwatch` syscalls when profiling is disabled.
  - [x] **Python & CLI throughput:**
    - Add `Engine.register_resource(url, data)` (and `clear_resources()`) in `pagedom-py` backed by `Arc<MemoryResourceLoader>` so repeated Python renders don't copy resource dicts across FFI on every call.
    - Add multi-file batch mode (`pagedom <input1.html> <input2.html> ... [--out-dir <dir>]`) in `pagedom-cli` leveraging `Engine::render_batch` across Rayon workers.
- **Expected Impact:** Eliminates multi-megabyte per-render copies in WASM/Python and cuts `Document::overlay` memory/CPU in half.
- **Acceptance Criteria:**
  - Repeated-WASM and 50-page overlay benchmarks confirm expected speedup and memory reduction; full test suite & `scripts/check_release.py` pass.

### Step P6 Results (Windows `x86_64`, `--release`)

#### P6 Micro-Benchmarks (`perf_overlay` & `perf_wasm`)

| Workload | Metric | P0 Baseline | Pre-P6 (P5) | Step P6 | Delta (vs P5 / P0) | Peak RSS (P0 → P6) | Hash Match |
| :--- | :--- | ---: | ---: | ---: | :--- | ---: | :---: |
| `perf_overlay` (50-page watermark, 10 runs) | `overlay()` median | 0.717 ms | 0.129 ms | **0.067 ms** | **1.93× faster** (`-48.1%`) / **10.7× faster** (`-90.7%`) | 26.6 → **17.3 MiB** (`-35.0%`) | exact (`8c69f9f07778d0c6`) |
| `perf_wasm` (50 renders, 5 MiB resources) | 50-render total / per-render median | 365.89 ms / 7.204 ms | 293.81 ms / 5.769 ms | **209.17 ms / 4.147 ms** | **1.40× faster** (`-28.8%`) / **1.75× faster** (`-42.8%`) | 21.5 → **13.7 MiB** (`-36.3%`) | exact (`5a20939b7ecdeeb5`) |

#### Corpus & Stress Peak RSS + End-to-End Summary (`P0 → P6`, `--runs 10 --profile`)

| Document | Warm Med (P0 → P6) | Total Speedup | Peak RSS (P0 → P5 → P6) | RSS Delta (vs P0) | SHA-256 Match |
| :--- | ---: | ---: | ---: | ---: | :---: |
| `01_utility_css.html` | 263.83 → 96.02 ms | **2.75× faster** (`-63.6%`) | 43.1 → 32.6 → **27.6 MiB** | **-36.0%** (`-15.5 MiB`) | exact (`89d42694d56e`) |
| `02_large_table.html` | 206.64 → 134.83 ms | **1.53× faster** (`-34.8%`) | 150.5 → 88.0 → **86.8 MiB** | **-42.3%** (`-63.7 MiB`) | exact (`a982fa0cdaa2`) |
| `02_financial_report.html` | 427.50 → 251.24 ms | **1.70× faster** (`-41.2%`) | 288.0 → 152.9 → **152.1 MiB** | **-47.2%** (`-135.9 MiB`) | exact (`37445fc356b0`) |
| `03_repeated_images_tiled.html` | 245.79 → 47.88 ms | **5.13× faster** (`-80.5%`) | 30.8 → 21.1 → **19.5 MiB** | **-36.7%** (`-11.3 MiB`) | exact (`0b15d9217fbc`) |
| `04_svg_fontface_report.html` | 882.42 → 35.55 ms | **24.8× faster** (`-96.0%`) | 27.8 → 36.8 → **35.3 MiB** | *(cached SVG fontdb)* | exact (`7785760df4e7`) |
| `05_styled_svg_report.html` | 23.70 → 6.18 ms | **3.83× faster** (`-73.9%`) | 15.4 → 26.2 → **26.1 MiB** | *(cached SVG fontdb)* | exact (`e1c5cd420bdc`) |

- All 13 corpus, stress, and template PDFs verified byte-for-byte deterministic under both Standard (exact SHA-256 match vs Steps P0–P5) and `--pdf-ua`; `cargo test --offline`, `cargo clippy --workspace --all-targets`, `cargo fmt --check`, `pagedom-wasm` (`native` + `wasm32-unknown-unknown` `js` & `raw-abi`), `pagedom-py` (clippy + live CPython PyO3 test), and `python scripts/check_release.py` all pass cleanly.
