# Pagedom — Agent Instructions

Pure-Rust, fragmentation-first HTML+CSS Paged Media to PDF engine (`pagedom` on crates.io/PyPI/npm, `pagedom-cli`, `pagedom-wasm` raw-abi). For release history and public API overview, see `CHANGELOG.md` and `README.md`.

## Non-Negotiable Invariants
- `#![forbid(unsafe_code)]` across all 7 workspace crates (`pagedom-dom`, `pagedom-css`, `pagedom-layout`, `pagedom-paint`, `pagedom-pdf-backend`, `pagedom`, `pagedom-cli`).
- Zero C/browser dependencies; pure-Rust stack (`html5ever`, `cssparser`, `parley`, `taffy`, `wuff`, `krilla`, `krilla-svg`).
- Flat arena storage (`NodeId`, `StructNodeId`, etc.), byte-for-byte deterministic PDF output (verified identical across `x86_64` and `wasm32`), and explicit untrusted-input budgets (`max_dom_nodes`, `max_pages`, `max_nesting_depth`).
- Zero warnings under `cargo test`, `cargo clippy --workspace --all-targets` (pedantic workspace lints), `cargo fmt --check`, and `wasm32-unknown-unknown` builds.

## Workspace Layout
- `crates/pagedom-dom` — Arena DOM (`html5ever`) + node/depth budgets.
- `crates/pagedom-css` — Indexed/Rayon-parallel CSS cascade, `@page`, `var(--*)`, `calc()`/`min()`/`max()`/`clamp()`.
- `crates/pagedom-layout` — Fragmentation-first block/inline/table/flex/grid/media/paged layout, `@font-face`, PDF/UA `StructTree`.
- `crates/pagedom-paint` — Parallel per-page `PageDisplayList` with semantic & artifact tags.
- `crates/pagedom-pdf-backend` — Deterministic `krilla` + `krilla-svg` emitter, links, outlines, XMP, PDF/UA-1.
- `crates/pagedom` (`pagedom`) & `crates/pagedom-cli` — Public `Engine`, profiler/flamegraphs, CLI binary.
- `crates/pagedom-py` (`python/`) & `crates/pagedom-wasm` — Excluded from root workspace; PyO3 `abi3-py39` wheel and `wasm32` (`js` + zero-import `raw-abi`) packages.

## Build, Test & Workflow
- **Dependency hygiene:** Run `cargo fetch` once per milestone (outside sandbox), then build/test offline inside sandbox.
- **Sandboxed Windows PowerShell test command:**
  ```powershell
  $msvc = (Get-ChildItem "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC" | Sort-Object Name -Descending | Select-Object -First 1).FullName
  $sdk  = (Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\Lib" | Sort-Object Name -Descending | Select-Object -First 1).FullName
  $env:PATH = "$env:USERPROFILE\.cargo\bin;$msvc\bin\Hostx64\x64;$env:PATH"
  $env:LIB  = "$msvc\lib\x64;$sdk\um\x64;$sdk\ucrt\x64"
  cargo test --offline
  ```
- **Release preflight:** `python scripts/check_release.py` (when releasing, push `main` first, then push only the single tag `git push origin vX.Y.Z` — never `git push --tags` — to avoid macOS runner contention).
- **Milestone hygiene:** 1 chat = 1 milestone. When finishing a milestone, run tests/clippy/fmt, record shipped changes in `CHANGELOG.md`, remove completed bullets from the roadmap below (keep this file under ~60 lines), and commit.

## Active Roadmap (`v0.8.0` shipped)
- Living step-by-step plans (pick 1 step per chat; check off items as they land):
  - `docs/refactor-plan.md` — Security hardening, bug fixes, DRY & module decomposition (Steps 1–9).
  - `docs/perf-plan.md` — Benchmark-driven speed & memory optimizations (Steps P0–P6).
  - `docs/feature-plan.md` — Closing WeasyPrint gaps & exceeding WeasyPrint (Steps F1–F8).
