"""Deterministic stress-fixture generator for Pagedom performance benchmarks (Step P0).

Generates 4 targeted HTML+CSS stress fixtures (plus PNG/TTF assets) covering the
worst-case patterns addressed in `docs/perf-plan.md` Steps P1-P5:

1. `01_utility_css.html`          -- 1,600+ `.class` rules, 2,400+ DOM nodes, active `@property` (P1 & P2)
2. `02_large_table.html`          -- 600 rows x 10 cols, repeating `<thead>`/`<tfoot>`, cell links (P2 & P3)
3. `03_repeated_images_tiled.html`-- 20 pages, shared header logo + tiled CSS `background-image` (P4 & P5)
4. `04_svg_fontface_report.html`  -- 20 inline SVGs + custom `@font-face` aliases (P4 & P5)

All generated files are pure-Python deterministic and gitignored.
"""

from __future__ import annotations

import shutil
import struct
import zlib
from pathlib import Path

STRESS_DIR = Path(__file__).resolve().parent


def _make_png(width: int, height: int, seed: int) -> bytes:
    """Build a deterministic valid RGBA PNG using Python stdlib only."""

    def chunk(kind: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(kind + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", crc)

    raw = bytearray()
    for y in range(height):
        raw.append(0)  # Filter type: None
        for x in range(width):
            r = (x * 19 + y * 37 + seed * 13) & 0xFF
            g = (x * 41 ^ y * 23 ^ (seed * 7)) & 0xFF
            b = (x * 7 + y * 53 + seed * 29) & 0xFF
            raw.extend((r, g, b, 255))

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    # Use low compression so the PNG is realistic (~8-32 KiB) while still compact.
    idat = zlib.compress(bytes(raw), level=1)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", idat)
        + chunk(b"IEND", b"")
    )


def _find_system_ttf() -> Path | None:
    candidates = [
        Path(r"C:\Windows\Fonts\arial.ttf"),
        Path(r"C:\Windows\Fonts\segoeui.ttf"),
        Path(r"C:\Windows\Fonts\calibri.ttf"),
        Path("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
        Path("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf"),
        Path("/usr/share/fonts/TTF/DejaVuSans.ttf"),
        Path("/System/Library/Fonts/Supplemental/Arial.ttf"),
        Path("/Library/Fonts/Arial.ttf"),
    ]
    for path in candidates:
        if path.is_file():
            return path
    return None


def generate_utility_css() -> Path:
    """Fixture 1: 1,600+ utility `.class` rules, 2,400+ DOM nodes, `@property` active."""
    rules: list[str] = [
        "@page { size: A4; margin: 16mm 14mm; @bottom-center { content: 'Page ' counter(page) ' / ' counter(pages); font-size: 8pt; color: #64748b; } }",
        "@property --accent-color { syntax: '<color>'; inherits: true; initial-value: #2563eb; }",
        "@property --card-pad { syntax: '<length>'; inherits: true; initial-value: 8pt; }",
        "@property --badge-bg { syntax: '<color>'; inherits: false; initial-value: #eff6ff; }",
        "@property --ring-width { syntax: '<length>'; inherits: false; initial-value: 1pt; }",
        "body { font-family: sans-serif; font-size: 8.5pt; color: #0f172a; margin: 0; }",
        "h1 { font-size: 16pt; margin: 0 0 10pt 0; }",
    ]

    # Spacing utilities (~480 rules)
    for n in range(1, 61):
        pt = n * 0.5
        rules.append(f".p-{n} {{ padding: {pt:.1f}pt; }}")
        rules.append(f".px-{n} {{ padding-left: {pt:.1f}pt; padding-right: {pt:.1f}pt; }}")
        rules.append(f".py-{n} {{ padding-top: {pt:.1f}pt; padding-bottom: {pt:.1f}pt; }}")
        rules.append(f".m-{n} {{ margin: {pt:.1f}pt; }}")
        rules.append(f".mb-{n} {{ margin-bottom: {pt:.1f}pt; }}")
        rules.append(f".mt-{n} {{ margin-top: {pt:.1f}pt; }}")
        rules.append(f".gap-{n} {{ gap: {pt:.1f}pt; }}")
        rules.append(f".rounded-{n} {{ border-radius: {min(pt, 12.0):.1f}pt; }}")

    # Color & border utilities (~600 rules)
    palette = [
        ("slate", "#0f172a", "#f8fafc", "#cbd5e1"),
        ("blue", "#1d4ed8", "#eff6ff", "#93c5fd"),
        ("emerald", "#047857", "#ecfdf5", "#6ee7b7"),
        ("amber", "#b45309", "#fffbeb", "#fcd34d"),
        ("rose", "#be123c", "#fff1f2", "#fda4af"),
        ("indigo", "#4338ca", "#eef2ff", "#a5b4fc"),
        ("cyan", "#0e7490", "#ecfeff", "#67e8f9"),
        ("violet", "#6d28d9", "#f5f3ff", "#c4b5fd"),
        ("teal", "#0f766e", "#f0fdfa", "#5eead4"),
        ("orange", "#c2410c", "#fff7ed", "#fdba74"),
    ]
    for name, fg, bg, bd in palette:
        for shade in range(50, 1000, 50):
            rules.append(f".text-{name}-{shade} {{ color: {fg}; }}")
            rules.append(f".bg-{name}-{shade} {{ background-color: {bg}; }}")
            rules.append(f".border-{name}-{shade} {{ border-color: {bd}; }}")

    # Typography, layout, border, width, opacity utilities (~550 rules)
    for n in range(1, 101):
        rules.append(f".w-pct-{n} {{ width: {n}%; }}")
        rules.append(f".op-{n} {{ opacity: {max(0.1, n / 100.0):.2f}; }}")
        rules.append(f".fs-{n} {{ font-size: {6.0 + (n % 14) * 0.5:.1f}pt; }}")
        rules.append(f".lh-{n} {{ line-height: {1.1 + (n % 10) * 0.08:.2f}; }}")
        rules.append(f".bw-{n} {{ border-width: {0.5 + (n % 4) * 0.5:.1f}pt; border-style: solid; }}")

    # Unused decoy rules & ID rules to stress bucket lookup
    for n in range(1, 121):
        rules.append(f".unused-util-{n} {{ letter-spacing: {(n % 5) * 0.1:.1f}pt; }}")
        rules.append(f"#section-id-{n} {{ border-left: 2pt solid var(--accent-color); }}")

    rules.extend([
        ".card { border: var(--ring-width) solid #cbd5e1; break-inside: avoid; background: #ffffff; }",
        ".card-hdr { display: flex; justify-content: space-between; align-items: center; border-bottom: 0.5pt solid #e2e8f0; }",
        ".badge { display: inline-block; background: var(--badge-bg); border: 0.5pt solid #bfdbfe; font-weight: 700; }",
        ".meta-row { display: flex; justify-content: space-between; }",
        ".font-bold { font-weight: 700; }",
        ".font-medium { font-weight: 500; }",
        ".uppercase { text-transform: uppercase; }",
        ".italic { font-style: italic; }",
    ])

    cards: list[str] = []
    # 160 cards * ~16 elements/card = ~2,560 DOM nodes (including text nodes -> ~4,500+ arena nodes)
    for i in range(1, 161):
        pal_name = palette[i % len(palette)][0]
        shade = 100 + (i % 9) * 100
        pad_cls = f"p-{(i % 6) + 8}"
        cards.append(
            f"<section id='section-id-{(i % 120) + 1}' class='card {pad_cls} mb-12 rounded-8 bg-{pal_name}-{shade} border-{pal_name}-{shade}'>"
            f"  <div class='card-hdr pb-4 mb-6'>"
            f"    <h2 class='fs-{(i % 10) + 8} font-bold text-{pal_name}-{shade} m-1'>Service Component #{i:03d}</h2>"
            f"    <span class='badge px-6 py-2 rounded-6 fs-3 text-{pal_name}-{shade} uppercase'>Tier {(i % 4) + 1}</span>"
            f"  </div>"
            f"  <p class='fs-5 lh-4 mb-4 text-slate-800'>"
            f"    Deterministic utility-class stress card {i} exercising selector bucket indexing, "
            f"    custom-property inheritance, and computed style allocation across deeply nested nodes."
            f"  </p>"
            f"  <div class='meta-row py-2 px-4 rounded-4 bg-slate-100'>"
            f"    <span class='fs-4 font-medium text-slate-700'>Region: EU-{(i % 7) + 1}</span>"
            f"    <span class='fs-4 italic text-{pal_name}-{shade}'>SLA: 99.{90 + (i % 9)}%</span>"
            f"    <span class='fs-4 font-bold text-slate-900'>Nodes: {(i * 17) % 512 + 16}</span>"
            f"  </div>"
            f"</section>"
        )

    css_text = "\n".join(rules)
    body_text = "\n".join(cards)
    html = f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Stress 01: Utility-CSS Heavy ({len(rules)} rules)</title>
  <style>
{css_text}
  </style>
</head>
<body>
  <h1 class="font-bold text-slate-900 mb-12">Utility-CSS Heavy Benchmark ({len(rules)} Rules, 160 Cards)</h1>
{body_text}
</body>
</html>
"""
    out = STRESS_DIR / "01_utility_css.html"
    out.write_text(html, encoding="utf-8")
    return out


def generate_large_table(rows: int = 600) -> Path:
    """Fixture 2: 600 rows x 10 cols paginated table with repeating thead/tfoot & cell links."""
    row_chunks: list[str] = []
    regions = ("US-EAST", "US-WEST", "EU-WEST", "AP-SOUTH", "EU-NORTH")
    statuses = ("SETTLED", "PENDING", "VERIFIED", "CLEARED")
    balance = 500_000.0
    for i in range(1, rows + 1):
        amt = ((i * 6151) % 12000) / 10.0 - 450.0
        fee = abs(amt) * 0.015
        balance += amt - fee
        reg = regions[i % len(regions)]
        st = statuses[i % len(statuses)]
        target_row = ((i + 37) % rows) + 1
        row_chunks.append(
            f"<tr id='row-{i}'>"
            f"<td><a href='#row-{target_row}'>TX-{i:05d}</a></td>"
            f"<td>2026-{(i % 12) + 1:02d}-{(i % 28) + 1:02d}</td>"
            f"<td>ACCT-{(i * 13) % 899 + 100}</td>"
            f"<td><a href='https://example.com/ledger/tx-{i:05d}'>Batch #{(i % 64) + 1:02d}</a></td>"
            f"<td>{reg}</td>"
            f"<td><span class='pill pill-{st.lower()}'>{st}</span></td>"
            f"<td class='num'>{(i % 19) + 1}</td>"
            f"<td class='num'>{amt:,.2f}</td>"
            f"<td class='num'>{fee:,.2f}</td>"
            f"<td class='num'>{balance:,.2f}</td>"
            f"</tr>"
        )

    rows_html = "\n".join(row_chunks)
    html = f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Stress 02: Large Paginated Table ({rows} x 10)</title>
  <style>
    @page {{
      size: A4 landscape;
      margin: 14mm 10mm 16mm 10mm;
      @top-left {{ content: "Large Paginated Table Stress ({rows} x 10)"; font-size: 7.5pt; color: #64748b; }}
      @bottom-right {{ content: "Page " counter(page) " of " counter(pages); font-size: 7.5pt; color: #475569; }}
    }}
    body {{ font-family: sans-serif; font-size: 7.5pt; color: #0f172a; margin: 0; }}
    h1 {{ font-size: 14pt; margin: 0 0 8pt 0; }}
    table {{ width: 100%; border-collapse: collapse; }}
    thead {{ display: table-header-group; }}
    tfoot {{ display: table-footer-group; }}
    tr {{ break-inside: avoid; }}
    th {{ background: #1e293b; color: #ffffff; text-align: left; padding: 4pt 4pt; font-size: 7pt; border: 0.5pt solid #334155; }}
    td {{ padding: 3pt 4pt; border-bottom: 0.5pt solid #e2e8f0; border-right: 0.5pt solid #f1f5f9; }}
    tfoot td {{ background: #f1f5f9; font-weight: 700; border-top: 1pt solid #64748b; }}
    tbody tr:nth-child(even) {{ background: #f8fafc; }}
    a {{ color: #1d4ed8; text-decoration: none; }}
    .num {{ text-align: right; font-variant-numeric: tabular-nums; }}
    .pill {{ display: inline-block; padding: 1pt 4pt; border-radius: 3pt; font-size: 6.5pt; font-weight: 700; }}
    .pill-settled {{ background: #dcfce7; color: #166534; }}
    .pill-pending {{ background: #fef3c7; color: #92400e; }}
    .pill-verified {{ background: #dbeafe; color: #1e40af; }}
    .pill-cleared {{ background: #f3e8ff; color: #6b21a8; }}
  </style>
</head>
<body>
  <h1>Large Paginated Table Stress ({rows} Rows &times; 10 Columns with Links)</h1>
  <table>
    <thead>
      <tr>
        <th>Tx ID</th>
        <th>Date</th>
        <th>Account</th>
        <th>Reference</th>
        <th>Region</th>
        <th>Status</th>
        <th class="num">Qty</th>
        <th class="num">Amount</th>
        <th class="num">Fee</th>
        <th class="num">Balance</th>
      </tr>
    </thead>
    <tbody>
{rows_html}
    </tbody>
    <tfoot>
      <tr>
        <td colspan="7">Total Entries: {rows}</td>
        <td class="num">—</td>
        <td class="num">—</td>
        <td class="num">{balance:,.2f}</td>
      </tr>
    </tfoot>
  </table>
</body>
</html>
"""
    out = STRESS_DIR / "02_large_table.html"
    out.write_text(html, encoding="utf-8")
    return out


def generate_repeated_images_tiled(pages: int = 20) -> Path:
    """Fixture 3: 20 pages, shared header logo + tiled CSS background-image."""
    logo_path = STRESS_DIR / "stress_logo.png"
    tile_path = STRESS_DIR / "stress_tile.png"
    logo_path.write_bytes(_make_png(96, 96, seed=1))
    tile_path.write_bytes(_make_png(32, 32, seed=2))

    sections: list[str] = []
    for p in range(1, pages + 1):
        br = "page-break" if p < pages else "last-page"
        sections.append(
            f"<section class='sheet {br}'>"
            f"  <div class='hdr'>"
            f"    <img src='stress_logo.png' width='40' height='40' alt='Company Logo' />"
            f"    <div>"
            f"      <h2 class='shadow-title'>Quarterly Visual Report — Section {p:02d}</h2>"
            f"      <p class='sub'>Repeated image cache &amp; tiled background-image benchmark page {p} of {pages}</p>"
            f"    </div>"
            f"  </div>"
            f"  <div class='tiled-hero'>"
            f"    <div class='hero-card'>Tiled Background Pattern Panel #{p:02d} (32&times;32 PNG repeated at 16pt)</div>"
            f"  </div>"
            f"  <div class='icon-strip'>"
            f"    <div class='icon-box'><img src='stress_logo.png' width='24' height='24' alt='Metric A' /><span>Metric A: {p * 12.5:.1f}%</span></div>"
            f"    <div class='icon-box'><img src='stress_logo.png' width='24' height='24' alt='Metric B' /><span>Metric B: {p * 410:,}</span></div>"
            f"    <div class='icon-box'><img src='stress_logo.png' width='24' height='24' alt='Metric C' /><span>Metric C: OK</span></div>"
            f"  </div>"
            f"  <p class='body-copy'>"
            f"    This page exercises repeated raster image decoding and caching in layout alongside "
            f"    per-tile PDF XObject reuse and cache-key hashing during display-list painting and PDF emission."
            f"  </p>"
            f"  <div class='tiled-footer'>Footer tiled strip — page {p:02d}</div>"
            f"</section>"
        )

    sections_html = "\n".join(sections)
    html = f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Stress 03: Repeated Images &amp; Tiled Background ({pages} pages)</title>
  <style>
    @page {{ size: A4; margin: 16mm; }}
    body {{ font-family: sans-serif; font-size: 9pt; color: #0f172a; margin: 0; }}
    h1 {{ font-size: 15pt; margin: 0 0 8pt 0; }}
    .page-break {{ break-after: page; }}
    .hdr {{ display: flex; align-items: center; gap: 10pt; border-bottom: 1pt solid #cbd5e1; padding-bottom: 8pt; margin-bottom: 12pt; }}
    .shadow-title {{ font-size: 13pt; margin: 0 0 3pt 0; color: #1e293b; text-shadow: 1pt 1pt 2pt rgba(15, 23, 42, 0.25); }}
    .sub {{ margin: 0; font-size: 8pt; color: #64748b; }}
    .tiled-hero {{
      height: 180pt;
      background-image: url("stress_tile.png");
      background-repeat: repeat;
      background-size: 16pt 16pt;
      border: 1pt solid #94a3b8;
      border-radius: 6pt;
      padding: 16pt;
      margin-bottom: 14pt;
    }}
    .hero-card {{
      background: rgba(255, 255, 255, 0.92);
      padding: 10pt 14pt;
      border-radius: 4pt;
      font-weight: 700;
      display: inline-block;
    }}
    .icon-strip {{ display: flex; gap: 12pt; margin-bottom: 14pt; }}
    .icon-box {{
      flex: 1;
      display: flex;
      align-items: center;
      gap: 6pt;
      padding: 8pt;
      border: 0.75pt solid #cbd5e1;
      border-radius: 4pt;
      background: #f8fafc;
    }}
    .body-copy {{ line-height: 1.5; color: #334155; margin-bottom: 16pt; }}
    .tiled-footer {{
      height: 72pt;
      background-image: url("stress_tile.png");
      background-repeat: repeat;
      background-size: 12pt 12pt;
      border: 0.75pt solid #cbd5e1;
      padding: 8pt;
      color: #0f172a;
      font-weight: 700;
    }}
  </style>
</head>
<body>
  <h1>Repeated Images &amp; Tiled Background Stress Report</h1>
{sections_html}
</body>
</html>
"""
    out = STRESS_DIR / "03_repeated_images_tiled.html"
    out.write_text(html, encoding="utf-8")
    return out


def generate_svg_fontface_report(chart_count: int = 20) -> Path:
    """Fixture 4: 20 inline SVGs + custom `@font-face` aliases."""
    font_dst = STRESS_DIR / "stress_font.ttf"
    src_font = _find_system_ttf()
    if src_font is not None and not font_dst.exists():
        shutil.copy2(src_font, font_dst)

    font_face_css = ""
    if font_dst.is_file():
        font_face_css = """
    @font-face {
      font-family: "StressSans";
      src: url("stress_font.ttf") format("truetype");
      font-weight: 400;
      font-style: normal;
    }
    @font-face {
      font-family: "StressHeading";
      src: url("stress_font.ttf") format("truetype");
      font-weight: 700;
      font-style: normal;
    }
"""

    charts: list[str] = []
    colors = ("#2563eb", "#0891b2", "#059669", "#d97706", "#dc2626", "#7c3aed")
    for idx in range(1, chart_count + 1):
        bars = []
        for b in range(8):
            val = 25 + ((idx * 17 + b * 29) % 95)
            bx = 42 + b * 44
            by = 128 - val
            fill = colors[(idx + b) % len(colors)]
            bars.append(
                f"<rect x='{bx}' y='{by}' width='28' height='{val}' rx='3' fill='{fill}' />"
                f"<text x='{bx + 14}' y='142' text-anchor='middle' font-family='StressSans' font-size='8' fill='#334155'>Q{b + 1}</text>"
                f"<text x='{bx + 14}' y='{by - 4}' text-anchor='middle' font-family='StressSans' font-size='7.5' fill='#0f172a'>{val}</text>"
            )
        bars_svg = "\n      ".join(bars)
        charts.append(
            f"<article class='chart-card'>"
            f"  <h2>Chart #{idx:02d} — Telemetry Series {(idx % 5) + 1}</h2>"
            f"  <svg width='420' height='156' viewBox='0 0 420 156' role='img' aria-label='Telemetry chart {idx}'>"
            f"    <title>Telemetry Chart {idx}</title>"
            f"    <rect x='0' y='0' width='420' height='156' rx='6' fill='#f8fafc' stroke='#cbd5e1' stroke-width='1' />"
            f"    <line x1='34' y1='24' x2='402' y2='24' stroke='#e2e8f0' stroke-width='0.75' />"
            f"    <line x1='34' y1='58' x2='402' y2='58' stroke='#e2e8f0' stroke-width='0.75' />"
            f"    <line x1='34' y1='92' x2='402' y2='92' stroke='#e2e8f0' stroke-width='0.75' />"
            f"    <line x1='34' y1='128' x2='402' y2='128' stroke='#64748b' stroke-width='1' />"
            f"    <text x='12' y='16' font-family='StressHeading' font-size='9.5' font-weight='700' fill='#0f172a'>Throughput Index #{idx:02d}</text>"
            f"    {bars_svg}"
            f"  </svg>"
            f"  <p>Series {idx} rendered with inline SVG text bound to custom @font-face family aliases.</p>"
            f"</article>"
        )

    charts_html = "\n".join(charts)
    html = f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>Stress 04: Inline SVG &amp; Custom @font-face ({chart_count} SVGs)</title>
  <style>
    @page {{ size: A4; margin: 16mm; }}
{font_face_css}
    body {{ font-family: "StressSans", sans-serif; font-size: 9pt; color: #0f172a; margin: 0; }}
    h1 {{ font-family: "StressHeading", sans-serif; font-size: 16pt; margin: 0 0 10pt 0; }}
    h2 {{ font-family: "StressHeading", sans-serif; font-size: 11pt; margin: 0 0 6pt 0; color: #1e293b; }}
    .chart-card {{
      border: 0.75pt solid #cbd5e1;
      border-radius: 6pt;
      padding: 10pt;
      margin-bottom: 12pt;
      break-inside: avoid;
      background: #ffffff;
    }}
    .chart-card p {{ margin: 6pt 0 0 0; font-size: 8.5pt; color: #475569; }}
  </style>
</head>
<body>
  <h1>Inline-SVG &amp; Custom @font-face Stress Report ({chart_count} Charts)</h1>
{charts_html}
</body>
</html>
"""
    out = STRESS_DIR / "04_svg_fontface_report.html"
    out.write_text(html, encoding="utf-8")
    return out


def ensure_stress_fixtures() -> list[Path]:
    STRESS_DIR.mkdir(parents=True, exist_ok=True)
    return [
        generate_utility_css(),
        generate_large_table(),
        generate_repeated_images_tiled(),
        generate_svg_fontface_report(),
    ]


if __name__ == "__main__":
    paths = ensure_stress_fixtures()
    for p in paths:
        print(f"Wrote {p} ({p.stat().st_size:,} bytes)")
