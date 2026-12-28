//! Full HTML/CSS table layout engine:
//! - HTML5 grid occupancy for `colspan` and `rowspan` (including `rowspan="0"`)
//! - `table-layout: fixed` and `table-layout: auto` column sizing with `parley` intrinsic widths
//! - `border-collapse: separate` (with `border-spacing`) and `border-collapse: collapse`
//!   (CSS 2.1 §17.6.2.1 border conflict resolution & half-border grid geometry)
//! - Row height resolution across `rowspan` and `vertical-align` (`top` / `middle` / `bottom`)
//! - Fragmentation-first pagination with repeating `<thead>` and `<tfoot>`, rowspan-safe
//!   atomic row clusters, `<caption>`, and nested blocks/tables inside cells.

use std::sync::{Arc, OnceLock};

use crate::resources::AssetContext;

use pagedom_css::{
    BorderCollapse, BorderSide, BorderStyle, Borders, BoxSizing, BreakRule, CaptionSide, Color,
    ComputedStyle, CornerRadii, Display, Pt, SizeValue, StyleTree, TableLayout, VerticalAlign,
};
use pagedom_dom::{Document, NodeId};
use parley::{FontContext as ParleyFontContext, LayoutContext};
#[cfg(feature = "parallel")]
use rayon::prelude::*;

use crate::accessibility::{DomTagMap, mark_fragments_as_artifact};
use crate::block::{
    BlockChild, BlockNode, BoxOverride, CounterEnv, Paginator, Stopwatch, build_block_element,
    collapse_margins, has_visible_box, layout_replaced_unpaginated,
    measure_replaced_intrinsic_widths, resolve_block_target_height, wrap_unpaginated_box,
};
use crate::inline::{PreparedInline, TextBrush, shape_inline_items};
use crate::media::resolve_background_layers;
use crate::taffy_layout::{layout_unpaginated_flex_grid, measure_flex_grid_intrinsic_widths};
use crate::{
    ArtifactKind, Fragment, FragmentKind, FragmentTag, LayoutError, Rect, ResolvedBackgroundLayer,
    WorkerFontSync,
};

/// Maximum HTML5 `colspan` value per WHATWG table processing model.
const MAX_COLSPAN: usize = 1000;
/// Maximum HTML5 `rowspan` value per WHATWG table processing model.
const MAX_ROWSPAN: usize = 65_534;

fn default_style_arc() -> Arc<ComputedStyle> {
    static DEFAULT: OnceLock<Arc<ComputedStyle>> = OnceLock::new();
    Arc::clone(DEFAULT.get_or_init(|| Arc::new(ComputedStyle::default())))
}

/// A parsed and grid-assigned HTML table ready for sizing and pagination.
#[derive(Debug, Clone)]
pub(crate) struct TableNode {
    pub id: Option<String>,
    pub style: Arc<ComputedStyle>,
    pub background_layers: Vec<ResolvedBackgroundLayer>,
    pub top_captions: Vec<BlockNode>,
    pub bottom_captions: Vec<BlockNode>,
    pub cols: Vec<TableCol>,
    pub header_sections: Vec<TableSection>,
    pub body_sections: Vec<TableSection>,
    pub footer_sections: Vec<TableSection>,
    pub num_cols: usize,
}

/// Column styling from `<col>` or `<colgroup>`.
#[derive(Debug, Clone)]
pub(crate) struct TableCol {
    pub width: SizeValue,
    pub background_color: Color,
    pub borders: Borders,
}

/// A table row group (`<thead>`, `<tbody>`, `<tfoot>`, or anonymous group).
#[derive(Debug, Clone)]
pub(crate) struct TableSection {
    pub style: Arc<ComputedStyle>,
    pub rows: Vec<TableRow>,
    pub cells: Vec<TableCell>,
    /// Occupancy matrix `grid[row][col] -> Option<cell_index_in_section>`.
    pub grid: Vec<Vec<Option<usize>>>,
}

/// A single `<tr>` row within a [`TableSection`].
#[derive(Debug, Clone)]
pub(crate) struct TableRow {
    pub style: Arc<ComputedStyle>,
}

/// A positioned `<td>` / `<th>` cell inside its enclosing [`TableSection`].
#[derive(Debug, Clone)]
pub(crate) struct TableCell {
    pub row: usize,
    pub col: usize,
    pub rowspan: usize,
    pub colspan: usize,
    pub style: Arc<ComputedStyle>,
    pub content: BlockNode,
}

struct RawRow {
    style: Arc<ComputedStyle>,
    cells: Vec<RawCell>,
}

struct RawCell {
    colspan: usize,
    rowspan: usize, // 0 means "span remaining rows in section"
    style: Arc<ComputedStyle>,
    content: BlockNode,
}

/// Builds a [`TableNode`] from a `display: table` DOM element.
#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::items_after_statements
)]
pub(crate) fn build_table_node(
    doc: &Document,
    style_tree: &StyleTree,
    table_id: NodeId,
    preserve_ws: bool,
    assets: AssetContext<'_>,
    active_href: Option<&str>,
    tag_map: &DomTagMap,
    counters: &mut CounterEnv,
) -> TableNode {
    let mut table_style = style_tree.get_arc(table_id);
    apply_html_width_attr(doc, table_id, &mut table_style);
    let table_counter_scope = counters.enter_element(&table_style);
    let id = doc
        .element(table_id)
        .and_then(|el| el.id())
        .map(ToString::to_string);

    let mut top_captions = Vec::new();
    let mut bottom_captions = Vec::new();
    let mut cols = Vec::new();
    let mut header_sections = Vec::new();
    let mut body_sections = Vec::new();
    let mut footer_sections = Vec::new();
    let mut loose_rows: Vec<RawRow> = Vec::new();
    let mut loose_cells: Vec<RawCell> = Vec::new();

    const MAX_CONTENTS_DEPTH: usize = 128;

    fn flush_loose_cells(loose_cells: &mut Vec<RawCell>, loose_rows: &mut Vec<RawRow>) {
        if !loose_cells.is_empty() {
            loose_rows.push(RawRow {
                style: default_style_arc(),
                cells: std::mem::take(loose_cells),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_table_children(
        doc: &Document,
        style_tree: &StyleTree,
        parent_id: NodeId,
        preserve_ws: bool,
        assets: AssetContext<'_>,
        active_href: Option<&str>,
        tag_map: &DomTagMap,
        counters: &mut CounterEnv,
        top_captions: &mut Vec<BlockNode>,
        bottom_captions: &mut Vec<BlockNode>,
        cols: &mut Vec<TableCol>,
        header_sections: &mut Vec<TableSection>,
        body_sections: &mut Vec<TableSection>,
        footer_sections: &mut Vec<TableSection>,
        loose_rows: &mut Vec<RawRow>,
        loose_cells: &mut Vec<RawCell>,
        contents_depth: usize,
    ) {
        for child_id in doc.children(parent_id) {
            let Some(el) = doc.element(child_id) else {
                continue;
            };
            let child_style = style_tree.get(child_id);
            match child_style.display {
                Display::None => {}
                Display::Contents => {
                    if contents_depth < MAX_CONTENTS_DEPTH {
                        let next_href = if el.tag.eq_ignore_ascii_case("a") {
                            el.attr("href").or(active_href)
                        } else {
                            active_href
                        };
                        collect_table_children(
                            doc,
                            style_tree,
                            child_id,
                            preserve_ws,
                            assets,
                            next_href,
                            tag_map,
                            counters,
                            top_captions,
                            bottom_captions,
                            cols,
                            header_sections,
                            body_sections,
                            footer_sections,
                            loose_rows,
                            loose_cells,
                            contents_depth + 1,
                        );
                    }
                }
                Display::TableCaption => {
                    let caption = build_block_element(
                        doc,
                        style_tree,
                        child_id,
                        preserve_ws,
                        assets,
                        active_href,
                        tag_map,
                        counters,
                    );
                    match caption.style.caption_side {
                        CaptionSide::Top => top_captions.push(caption),
                        CaptionSide::Bottom => bottom_captions.push(caption),
                    }
                }
                Display::TableColumnGroup => {
                    collect_colgroup(doc, style_tree, child_id, cols);
                }
                Display::TableColumn => {
                    collect_col(doc, style_tree, child_id, None, cols);
                }
                Display::TableHeaderGroup => {
                    flush_loose_cells(loose_cells, loose_rows);
                    flush_loose_rows(loose_rows, body_sections);
                    let sec = build_section(
                        doc,
                        style_tree,
                        child_id,
                        preserve_ws,
                        assets,
                        active_href,
                        tag_map,
                        counters,
                    );
                    if !sec.rows.is_empty() {
                        header_sections.push(sec);
                    }
                }
                Display::TableFooterGroup => {
                    flush_loose_cells(loose_cells, loose_rows);
                    flush_loose_rows(loose_rows, body_sections);
                    let sec = build_section(
                        doc,
                        style_tree,
                        child_id,
                        preserve_ws,
                        assets,
                        active_href,
                        tag_map,
                        counters,
                    );
                    if !sec.rows.is_empty() {
                        footer_sections.push(sec);
                    }
                }
                Display::TableRowGroup => {
                    flush_loose_cells(loose_cells, loose_rows);
                    flush_loose_rows(loose_rows, body_sections);
                    let sec = build_section(
                        doc,
                        style_tree,
                        child_id,
                        preserve_ws,
                        assets,
                        active_href,
                        tag_map,
                        counters,
                    );
                    if !sec.rows.is_empty() {
                        body_sections.push(sec);
                    }
                }
                Display::TableRow => {
                    flush_loose_cells(loose_cells, loose_rows);
                    loose_rows.push(build_raw_row(
                        doc,
                        style_tree,
                        child_id,
                        preserve_ws,
                        assets,
                        active_href,
                        tag_map,
                        counters,
                    ));
                }
                Display::TableCell => {
                    let cell = build_raw_cell(
                        doc,
                        style_tree,
                        child_id,
                        preserve_ws,
                        assets,
                        active_href,
                        tag_map,
                        counters,
                    );
                    loose_cells.push(cell);
                }
                _ => {
                    // Fallback: treat direct `tr`-like elements if author overrode display weirdly,
                    // otherwise ignore stray non-table children inside <table>.
                    if el.tag.eq_ignore_ascii_case("tr") {
                        flush_loose_cells(loose_cells, loose_rows);
                        loose_rows.push(build_raw_row(
                            doc,
                            style_tree,
                            child_id,
                            preserve_ws,
                            assets,
                            active_href,
                            tag_map,
                            counters,
                        ));
                    }
                }
            }
        }
    }

    collect_table_children(
        doc,
        style_tree,
        table_id,
        preserve_ws,
        assets,
        active_href,
        tag_map,
        counters,
        &mut top_captions,
        &mut bottom_captions,
        &mut cols,
        &mut header_sections,
        &mut body_sections,
        &mut footer_sections,
        &mut loose_rows,
        &mut loose_cells,
        0,
    );
    flush_loose_cells(&mut loose_cells, &mut loose_rows);
    flush_loose_rows(&mut loose_rows, &mut body_sections);
    counters.leave_element(table_counter_scope);

    let mut num_cols = cols.len();
    for sec in header_sections
        .iter()
        .chain(body_sections.iter())
        .chain(footer_sections.iter())
    {
        for row_grid in &sec.grid {
            num_cols = num_cols.max(row_grid.len());
        }
    }

    // Pad every section's occupancy grid to `num_cols` so all grid accesses are in-bounds.
    for sec in header_sections
        .iter_mut()
        .chain(body_sections.iter_mut())
        .chain(footer_sections.iter_mut())
    {
        for row_grid in &mut sec.grid {
            row_grid.resize(num_cols, None);
        }
    }

    let background_layers = resolve_background_layers(&table_style, assets);
    TableNode {
        id,
        style: table_style,
        background_layers,
        top_captions,
        bottom_captions,
        cols,
        header_sections,
        body_sections,
        footer_sections,
        num_cols,
    }
}

fn collect_colgroup(
    doc: &Document,
    style_tree: &StyleTree,
    colgroup_id: NodeId,
    out_cols: &mut Vec<TableCol>,
) {
    let cg_style = style_tree.get(colgroup_id);
    let mut had_col_child = false;
    for child_id in doc.children(colgroup_id) {
        if doc.element(child_id).is_none() {
            continue;
        }
        let child_style = style_tree.get(child_id);
        if child_style.display == Display::TableColumn {
            had_col_child = true;
            collect_col(doc, style_tree, child_id, Some(cg_style), out_cols);
        }
    }
    if !had_col_child {
        collect_col(doc, style_tree, colgroup_id, None, out_cols);
    }
}

fn collect_col(
    doc: &Document,
    style_tree: &StyleTree,
    col_id: NodeId,
    parent_group: Option<&ComputedStyle>,
    out_cols: &mut Vec<TableCol>,
) {
    let mut style = style_tree.get_arc(col_id);
    apply_html_width_attr(doc, col_id, &mut style);
    let bg = if style.background_color.a > 0 {
        style.background_color
    } else {
        parent_group.map_or(Color::TRANSPARENT, |p| p.background_color)
    };
    let borders = if has_any_border(style.borders) {
        style.borders
    } else {
        parent_group.map_or_else(Borders::default, |p| p.borders)
    };
    let span = doc
        .element(col_id)
        .and_then(|el| el.attr("span"))
        .and_then(parse_positive_span)
        .unwrap_or(1)
        .min(MAX_COLSPAN);

    for _ in 0..span {
        out_cols.push(TableCol {
            width: style.width.clone(),
            background_color: bg,
            borders,
        });
    }
}

/// Minimum row count before section row building fans out across Rayon threads.
#[cfg(feature = "parallel")]
const PARALLEL_ROWS_THRESHOLD: usize = 64;
/// Minimum cell count before cell measurement/layout fans out across Rayon threads.
#[cfg(feature = "parallel")]
const PARALLEL_CELLS_THRESHOLD: usize = 32;

#[allow(
    clippy::items_after_statements,
    clippy::too_many_lines,
    clippy::too_many_arguments
)]
fn build_section(
    doc: &Document,
    style_tree: &StyleTree,
    section_id: NodeId,
    preserve_ws: bool,
    assets: AssetContext<'_>,
    active_href: Option<&str>,
    tag_map: &DomTagMap,
    counters: &mut CounterEnv,
) -> TableSection {
    enum SectionItem<'a> {
        Row(NodeId, Option<&'a str>),
        LooseCell(NodeId, Option<&'a str>),
    }

    let section_style = style_tree.get_arc(section_id);
    let section_counter_scope = counters.enter_element(&section_style);

    fn collect_section_items<'a>(
        doc: &'a Document,
        style_tree: &StyleTree,
        parent_id: NodeId,
        active_href: Option<&'a str>,
        items: &mut Vec<SectionItem<'a>>,
        has_loose: &mut bool,
        contents_depth: usize,
    ) {
        for child_id in doc.children(parent_id) {
            let Some(el) = doc.element(child_id) else {
                continue;
            };
            match style_tree.get(child_id).display {
                Display::Contents if contents_depth < 128 => {
                    let next_href = if el.tag.eq_ignore_ascii_case("a") {
                        el.attr("href").or(active_href)
                    } else {
                        active_href
                    };
                    collect_section_items(
                        doc,
                        style_tree,
                        child_id,
                        next_href,
                        items,
                        has_loose,
                        contents_depth + 1,
                    );
                }
                Display::TableRow => items.push(SectionItem::Row(child_id, active_href)),
                Display::TableCell => {
                    *has_loose = true;
                    items.push(SectionItem::LooseCell(child_id, active_href));
                }
                _ => {}
            }
        }
    }

    // Fast path: collect direct row/cell children first so large sections can build rows in parallel.
    let mut items = Vec::new();
    let mut has_loose = false;
    collect_section_items(
        doc,
        style_tree,
        section_id,
        active_href,
        &mut items,
        &mut has_loose,
        0,
    );

    // Rows are only built in parallel when no node inside the section can mutate
    // `CounterEnv`: workers each receive a snapshot, so counter side effects would
    // diverge from the sequential (wasm32) path and break cross-target determinism.
    #[cfg(feature = "parallel")]
    let use_parallel_rows = !has_loose
        && items.len() >= PARALLEL_ROWS_THRESHOLD
        && !section_mutates_counters(doc, style_tree, section_id);
    #[cfg(not(feature = "parallel"))]
    let use_parallel_rows = {
        let _ = has_loose;
        false
    };

    let raw_rows = if use_parallel_rows {
        #[cfg(feature = "parallel")]
        {
            let row_ids: Vec<(NodeId, Option<&str>)> = items
                .into_iter()
                .filter_map(|it| match it {
                    SectionItem::Row(id, href) => Some((id, href)),
                    SectionItem::LooseCell(..) => None,
                })
                .collect();
            let snap = counters.snapshot();
            row_ids
                .par_iter()
                .map(|&(row_id, row_href)| {
                    let mut worker_counters = CounterEnv::from_snapshot(&snap);
                    build_raw_row(
                        doc,
                        style_tree,
                        row_id,
                        preserve_ws,
                        assets,
                        row_href,
                        tag_map,
                        &mut worker_counters,
                    )
                })
                .collect()
        }
        #[cfg(not(feature = "parallel"))]
        {
            unreachable!()
        }
    } else {
        let mut raw_rows = Vec::with_capacity(items.len());
        let mut loose_cells = Vec::new();
        for item in items {
            match item {
                SectionItem::Row(child_id, row_href) => {
                    if !loose_cells.is_empty() {
                        raw_rows.push(RawRow {
                            style: default_style_arc(),
                            cells: std::mem::take(&mut loose_cells),
                        });
                    }
                    raw_rows.push(build_raw_row(
                        doc,
                        style_tree,
                        child_id,
                        preserve_ws,
                        assets,
                        row_href,
                        tag_map,
                        counters,
                    ));
                }
                SectionItem::LooseCell(child_id, cell_href) => {
                    loose_cells.push(build_raw_cell(
                        doc,
                        style_tree,
                        child_id,
                        preserve_ws,
                        assets,
                        cell_href,
                        tag_map,
                        counters,
                    ));
                }
            }
        }
        if !loose_cells.is_empty() {
            raw_rows.push(RawRow {
                style: default_style_arc(),
                cells: loose_cells,
            });
        }
        raw_rows
    };
    counters.leave_element(section_counter_scope);

    assign_section_grid(section_style, raw_rows)
}

/// Returns `true` when any node in the subtree rooted at `section_id` (or one of its
/// `::before` / `::after` pseudo-elements) can mutate the [`CounterEnv`]: explicit
/// `counter-reset` / `counter-increment`, implicit `list-item` counters (`display:
/// list-item`, `<ol>` / `<ul>` / `<li>`), or GCPM `float: footnote` call numbering.
#[cfg(feature = "parallel")]
fn section_mutates_counters(doc: &Document, style_tree: &StyleTree, section_id: NodeId) -> bool {
    fn style_mutates(style: &ComputedStyle) -> bool {
        !style.counter_reset().is_empty()
            || !style.counter_increment().is_empty()
            || style.display == Display::ListItem
            || style.float_mode == pagedom_css::FloatMode::Footnote
    }
    doc.descendants(section_id).any(|id| {
        let Some(el) = doc.element(id) else {
            return false;
        };
        if ["ol", "ul", "li", "menu"]
            .iter()
            .any(|t| el.tag.eq_ignore_ascii_case(t))
        {
            return true;
        }
        style_mutates(style_tree.get(id))
            || style_tree.before_style(id).is_some_and(style_mutates)
            || style_tree.after_style(id).is_some_and(style_mutates)
    })
}

fn flush_loose_rows(loose_rows: &mut Vec<RawRow>, body_sections: &mut Vec<TableSection>) {
    if loose_rows.is_empty() {
        return;
    }
    let rows = std::mem::take(loose_rows);
    body_sections.push(assign_section_grid(default_style_arc(), rows));
}

#[allow(clippy::items_after_statements)]
#[allow(clippy::too_many_arguments)]
fn build_raw_row(
    doc: &Document,
    style_tree: &StyleTree,
    row_id: NodeId,
    preserve_ws: bool,
    assets: AssetContext<'_>,
    active_href: Option<&str>,
    tag_map: &DomTagMap,
    counters: &mut CounterEnv,
) -> RawRow {
    let style = style_tree.get_arc(row_id);
    let row_counter_scope = counters.enter_element(&style);
    let mut cells = Vec::new();
    #[allow(clippy::too_many_arguments)]
    fn collect_row_cells(
        doc: &Document,
        style_tree: &StyleTree,
        parent_id: NodeId,
        preserve_ws: bool,
        assets: AssetContext<'_>,
        active_href: Option<&str>,
        tag_map: &DomTagMap,
        counters: &mut CounterEnv,
        cells: &mut Vec<RawCell>,
        contents_depth: usize,
    ) {
        for child_id in doc.children(parent_id) {
            let Some(el) = doc.element(child_id) else {
                continue;
            };
            let child_style = style_tree.get(child_id);
            if child_style.display == Display::None {
                continue;
            }
            if child_style.display == Display::Contents {
                if contents_depth < 128 {
                    let next_href = if el.tag.eq_ignore_ascii_case("a") {
                        el.attr("href").or(active_href)
                    } else {
                        active_href
                    };
                    collect_row_cells(
                        doc,
                        style_tree,
                        child_id,
                        preserve_ws,
                        assets,
                        next_href,
                        tag_map,
                        counters,
                        cells,
                        contents_depth + 1,
                    );
                }
                continue;
            }
            cells.push(build_raw_cell(
                doc,
                style_tree,
                child_id,
                preserve_ws,
                assets,
                active_href,
                tag_map,
                counters,
            ));
        }
    }

    collect_row_cells(
        doc,
        style_tree,
        row_id,
        preserve_ws,
        assets,
        active_href,
        tag_map,
        counters,
        &mut cells,
        0,
    );
    counters.leave_element(row_counter_scope);
    RawRow { style, cells }
}

#[allow(clippy::too_many_arguments)]
fn build_raw_cell(
    doc: &Document,
    style_tree: &StyleTree,
    cell_id: NodeId,
    preserve_ws: bool,
    assets: AssetContext<'_>,
    active_href: Option<&str>,
    tag_map: &DomTagMap,
    counters: &mut CounterEnv,
) -> RawCell {
    let mut style = style_tree.get_arc(cell_id);
    apply_html_width_attr(doc, cell_id, &mut style);

    let (colspan, rowspan) = doc.element(cell_id).map_or((1, 1), |el| {
        let cs = el
            .attr("colspan")
            .and_then(parse_positive_span)
            .unwrap_or(1)
            .min(MAX_COLSPAN);
        let rs = el
            .attr("rowspan")
            .and_then(parse_rowspan)
            .unwrap_or(1)
            .min(MAX_ROWSPAN);
        (cs, rs)
    });

    let content = build_block_element(
        doc,
        style_tree,
        cell_id,
        preserve_ws,
        assets,
        active_href,
        tag_map,
        counters,
    );
    RawCell {
        colspan,
        rowspan,
        style,
        content,
    }
}

/// Executes HTML5 table grid occupancy within one [`TableSection`].
///
/// `rowspan` is strictly bounded to the section, and `rowspan == 0` spans to
/// the final row of the section.
fn assign_section_grid(section_style: Arc<ComputedStyle>, raw_rows: Vec<RawRow>) -> TableSection {
    let row_count = raw_rows.len();
    let mut rows = Vec::with_capacity(row_count);
    let mut cells = Vec::new();
    let mut grid: Vec<Vec<Option<usize>>> = vec![Vec::new(); row_count];

    for (r, raw_row) in raw_rows.into_iter().enumerate() {
        rows.push(TableRow {
            style: raw_row.style,
        });
        let mut c = 0_usize;

        for raw_cell in raw_row.cells {
            while c < grid[r].len() && grid[r][c].is_some() {
                c += 1;
            }
            let eff_rowspan = if raw_cell.rowspan == 0 {
                row_count - r
            } else {
                raw_cell.rowspan.min(row_count - r).max(1)
            };
            let eff_colspan = raw_cell.colspan.max(1);
            let cell_idx = cells.len();

            cells.push(TableCell {
                row: r,
                col: c,
                rowspan: eff_rowspan,
                colspan: eff_colspan,
                style: raw_cell.style,
                content: raw_cell.content,
            });

            for row_slots in &mut grid[r..(r + eff_rowspan)] {
                if row_slots.len() < c + eff_colspan {
                    row_slots.resize(c + eff_colspan, None);
                }
                for slot in &mut row_slots[c..(c + eff_colspan)] {
                    // Only claim unoccupied slots so malformed overlapping rowspans never panic.
                    if slot.is_none() {
                        *slot = Some(cell_idx);
                    }
                }
            }
            c += eff_colspan;
        }
    }

    TableSection {
        style: section_style,
        rows,
        cells,
        grid,
    }
}

fn parse_positive_span(s: &str) -> Option<usize> {
    let digits = s.trim();
    let val: usize = digits.parse().ok()?;
    if val >= 1 { Some(val) } else { None }
}

fn parse_rowspan(s: &str) -> Option<usize> {
    s.trim().parse().ok()
}

fn apply_html_width_attr(doc: &Document, node_id: NodeId, style: &mut Arc<ComputedStyle>) {
    if style.width != SizeValue::Auto {
        return;
    }
    let Some(el) = doc.element(node_id) else {
        return;
    };
    let Some(raw) = el.attr("width").map(str::trim) else {
        return;
    };
    if raw.is_empty() {
        return;
    }
    let parsed = if let Some(pct_str) = raw.strip_suffix('%') {
        pct_str
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|&pct| pct.is_finite() && pct >= 0.0)
            .map(SizeValue::Percent)
    } else if let Some(px_str) = raw.strip_suffix("px") {
        px_str
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|&px| px.is_finite() && px >= 0.0)
            .map(|px| SizeValue::Length(Pt::from_px(px)))
    } else if let Some(pt_str) = raw.strip_suffix("pt") {
        pt_str
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|&pt| pt.is_finite() && pt >= 0.0)
            .map(|pt| SizeValue::Length(Pt(pt)))
    } else {
        raw.parse::<f32>()
            .ok()
            .filter(|&px| px.is_finite() && px >= 0.0)
            .map(|px| SizeValue::Length(Pt::from_px(px)))
    };
    if let Some(width) = parsed {
        Arc::make_mut(style).width = width;
    }
}

// ============================================================================
// Intrinsic Widths & Column Sizing
// ============================================================================

/// Pre-shaped cell cache to avoid double-shaping simple inline cells between
/// column sizing and cell layout.
enum CachedCell {
    SimpleInline(Box<PreparedInline>),
    Complex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Header,
    Body,
    Footer,
}

struct PreparedTableCache {
    header: Vec<Vec<CachedCell>>,
    body: Vec<Vec<CachedCell>>,
    footer: Vec<Vec<CachedCell>>,
}

impl PreparedTableCache {
    fn new_empty(table: &TableNode) -> Self {
        let make = |secs: &[TableSection]| {
            secs.iter()
                .map(|s| (0..s.cells.len()).map(|_| CachedCell::Complex).collect())
                .collect()
        };
        Self {
            header: make(&table.header_sections),
            body: make(&table.body_sections),
            footer: make(&table.footer_sections),
        }
    }

    fn section_slice_mut(&mut self, kind: SectionKind, section_idx: usize) -> &mut [CachedCell] {
        match kind {
            SectionKind::Header => &mut self.header[section_idx],
            SectionKind::Body => &mut self.body[section_idx],
            SectionKind::Footer => &mut self.footer[section_idx],
        }
    }
}

/// Computed horizontal geometry for a table.
struct TableHorizontalGeometry {
    /// Left X coordinate of the table border-box in page coordinates.
    table_x: Pt,
    /// Total border-box width of the table.
    table_width: Pt,
    /// Resolved width for each column `0..num_cols`.
    /// - Separate mode: cell border-box width of column `c`.
    /// - Collapse mode: center-to-center distance between vertical grid lines `c` and `c + 1`.
    col_widths: Vec<f32>,
    /// Left coordinate of each column `c` (cell border-box left in separate mode,
    /// or vertical grid line `x_grid[c]` in collapse mode).
    col_xs: Vec<f32>,
    /// Vertical border spacing (`0.0` in collapse mode).
    spacing_v: f32,
    /// Half-width of outer left collapsed border (`0.0` in separate mode).
    outer_left_half: f32,
    /// Half-width of outer right collapsed border (`0.0` in separate mode).
    outer_right_half: f32,
    /// Whether the table's computed CSS `direction` is `rtl` (column 0 on the right).
    is_rtl: bool,
}

impl TableHorizontalGeometry {
    fn cell_span_bounds(&self, col: usize, colspan: usize) -> (f32, f32) {
        let last_col = (col + colspan)
            .saturating_sub(1)
            .min(self.col_widths.len() - 1);
        let x0 = self.col_xs[col].min(self.col_xs[last_col]);
        let x1 = (self.col_xs[col] + self.col_widths[col])
            .max(self.col_xs[last_col] + self.col_widths[last_col]);
        (x0, (x1 - x0).max(1.0))
    }
}

/// Computes intrinsic `(min_width, max_width)` of a [`TableNode`] (used when a table
/// is nested inside another table cell).
pub(crate) fn measure_table_intrinsic_widths(
    table: &TableNode,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> (f32, f32) {
    if table.num_cols == 0 {
        return (0.0, 0.0);
    }
    let is_collapse = table.style.border_collapse == BorderCollapse::Collapse;
    let spacing_h = if is_collapse {
        0.0
    } else {
        table.style.border_spacing.0.raw().max(0.0)
    };
    let mut cache = PreparedTableCache::new_empty(table);
    let col_metrics = compute_auto_column_metrics(
        table,
        spacing_h,
        is_collapse,
        &mut cache,
        font_cx,
        None,
        layout_cx,
    );
    let sum_min: f32 = col_metrics.min_w.iter().sum();
    let sum_max: f32 = col_metrics.max_w.iter().sum();
    let gaps = if is_collapse {
        0.0
    } else {
        spacing_h * ((table.num_cols + 1) as f32)
    };
    let chrome = if is_collapse {
        let bw = table.style.borders.widths();
        f32::midpoint(bw.left.raw(), bw.right.raw())
    } else {
        table.style.borders.widths().horizontal().raw() + table.style.padding.horizontal().raw()
    };
    let margin_h = table.style.margin.horizontal().raw();
    (
        sum_min + gaps + chrome + margin_h,
        sum_max + gaps + chrome + margin_h,
    )
}

/// Computes intrinsic `(min_width, max_width)` of a [`BlockNode`] (for cell/flex/grid sizing).
pub(crate) fn measure_block_intrinsic_widths(
    block: &BlockNode,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> (f32, f32) {
    let bw = block.style.borders.widths();
    let h_chrome_no_margin = bw.horizontal().raw() + block.style.padding.horizontal().raw();
    let margin_h = block.style.margin.horizontal().raw();
    let chrome = margin_h + h_chrome_no_margin;

    if let SizeValue::Length(pt) = block.style.width {
        let border_w = match block.style.box_sizing {
            BoxSizing::BorderBox => pt.raw().max(h_chrome_no_margin),
            BoxSizing::ContentBox => pt.raw().max(0.0) + h_chrome_no_margin,
        };
        let w = border_w + margin_h;
        return (w, w);
    }

    let mut min_w = 0.0_f32;
    let mut max_w = 0.0_f32;
    for child in &block.children {
        let (c_min, c_max) = match child {
            BlockChild::Inline { items, style, .. } => {
                let prepared = PreparedInline::prepare(items, style, font_cx, layout_cx);
                prepared.content_widths()
            }
            BlockChild::Block(b) => measure_block_intrinsic_widths(b, font_cx, layout_cx),
            BlockChild::FlexGrid(fg) => measure_flex_grid_intrinsic_widths(fg, font_cx, layout_cx),
            BlockChild::Table(t) => measure_table_intrinsic_widths(t, font_cx, layout_cx),
            BlockChild::Replaced(r) => measure_replaced_intrinsic_widths(r),
            BlockChild::RunningElement { .. } => (0.0, 0.0),
        };
        min_w = min_w.max(c_min);
        max_w = max_w.max(c_max);
    }
    (min_w + chrome, max_w + chrome)
}

fn cell_horizontal_chrome(cell: &TableCell, is_collapse: bool) -> f32 {
    let bw = cell.style.borders.widths();
    let border_h = if is_collapse {
        f32::midpoint(bw.left.raw(), bw.right.raw())
    } else {
        bw.horizontal().raw()
    };
    border_h + cell.style.padding.horizontal().raw()
}

fn measure_cell_intrinsic_widths(
    cell: &TableCell,
    is_collapse: bool,
    cache_slot: &mut CachedCell,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> (f32, f32) {
    let chrome = cell_horizontal_chrome(cell, is_collapse);

    if cell.content.children.len() == 1
        && let BlockChild::Inline { items, style, .. } = &cell.content.children[0]
    {
        let prepared = PreparedInline::prepare(items, style, font_cx, layout_cx);
        let (c_min, c_max) = prepared.content_widths();
        *cache_slot = CachedCell::SimpleInline(Box::new(prepared));
        return (c_min + chrome, c_max + chrome);
    }

    let mut min_w = 0.0_f32;
    let mut max_w = 0.0_f32;
    for child in &cell.content.children {
        let (c_min, c_max) = match child {
            BlockChild::Inline { items, style, .. } => {
                let prepared = PreparedInline::prepare(items, style, font_cx, layout_cx);
                prepared.content_widths()
            }
            BlockChild::Block(b) => measure_block_intrinsic_widths(b, font_cx, layout_cx),
            BlockChild::FlexGrid(fg) => measure_flex_grid_intrinsic_widths(fg, font_cx, layout_cx),
            BlockChild::Table(t) => measure_table_intrinsic_widths(t, font_cx, layout_cx),
            BlockChild::Replaced(r) => measure_replaced_intrinsic_widths(r),
            BlockChild::RunningElement { .. } => (0.0, 0.0),
        };
        min_w = min_w.max(c_min);
        max_w = max_w.max(c_max);
    }
    (min_w + chrome, max_w + chrome)
}

struct AutoColumnMetrics {
    min_w: Vec<f32>,
    max_w: Vec<f32>,
    spec_len: Vec<Option<f32>>,
    spec_pct: Vec<Option<f32>>,
}

struct SpanConstraint {
    col: usize,
    colspan: usize,
    min_w: f32,
    max_w: f32,
    spec_width: SizeValue,
    box_sizing: BoxSizing,
    chrome: f32,
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn compute_auto_column_metrics(
    table: &TableNode,
    spacing_h: f32,
    is_collapse: bool,
    cache: &mut PreparedTableCache,
    font_cx: &mut ParleyFontContext,
    worker_sync: Option<&WorkerFontSync>,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> AutoColumnMetrics {
    let n = table.num_cols;
    let mut min_w = vec![0.0_f32; n];
    let mut max_w = vec![0.0_f32; n];
    let mut spec_len: Vec<Option<f32>> = vec![None; n];
    let mut spec_pct: Vec<Option<f32>> = vec![None; n];

    // Seed from <col> definitions.
    for (c, col) in table.cols.iter().enumerate().take(n) {
        match &col.width {
            SizeValue::Length(pt) => spec_len[c] = Some(pt.raw().max(0.0)),
            SizeValue::Percent(pct) => spec_pct[c] = Some(pct.max(0.0)),
            SizeValue::Calc(expr) if expr.is_percent_free() => {
                spec_len[c] = Some(expr.evaluate(Pt::ZERO).raw().max(0.0));
            }
            SizeValue::Auto
            | SizeValue::MinContent
            | SizeValue::MaxContent
            | SizeValue::FitContent
            | SizeValue::Calc(_) => {}
        }
    }

    let mut span_constraints: Vec<SpanConstraint> = Vec::new();

    let all_sections: Vec<(SectionKind, usize, &TableSection)> = table
        .header_sections
        .iter()
        .enumerate()
        .map(|(i, s)| (SectionKind::Header, i, s))
        .chain(
            table
                .body_sections
                .iter()
                .enumerate()
                .map(|(i, s)| (SectionKind::Body, i, s)),
        )
        .chain(
            table
                .footer_sections
                .iter()
                .enumerate()
                .map(|(i, s)| (SectionKind::Footer, i, s)),
        )
        .collect();

    for (kind, section_idx, sec) in all_sections {
        let cache_slice = cache.section_slice_mut(kind, section_idx);
        #[cfg(not(feature = "parallel"))]
        let _ = worker_sync;
        #[cfg(feature = "parallel")]
        let measured: Vec<(f32, f32)> = if sec.cells.len() >= PARALLEL_CELLS_THRESHOLD
            && let Some(ws) = worker_sync
        {
            let threads = rayon::current_num_threads().max(1);
            let chunk_size = (sec.cells.len() / (threads * 2)).max(64);
            let mut out = vec![(0.0_f32, 0.0_f32); sec.cells.len()];
            sec.cells
                .par_chunks(chunk_size)
                .zip(cache_slice.par_chunks_mut(chunk_size))
                .zip(out.par_chunks_mut(chunk_size))
                .for_each(|((cell_chunk, slot_chunk), out_chunk)| {
                    ws.with_contexts(|fc, lc| {
                        for ((cell, slot), dst) in cell_chunk
                            .iter()
                            .zip(slot_chunk.iter_mut())
                            .zip(out_chunk.iter_mut())
                        {
                            *dst = measure_cell_intrinsic_widths(cell, is_collapse, slot, fc, lc);
                        }
                    });
                });
            out
        } else {
            sec.cells
                .iter()
                .zip(cache_slice.iter_mut())
                .map(|(cell, slot)| {
                    measure_cell_intrinsic_widths(cell, is_collapse, slot, font_cx, layout_cx)
                })
                .collect()
        };
        #[cfg(not(feature = "parallel"))]
        let measured: Vec<(f32, f32)> = sec
            .cells
            .iter()
            .zip(cache_slice.iter_mut())
            .map(|(cell, slot)| {
                measure_cell_intrinsic_widths(cell, is_collapse, slot, font_cx, layout_cx)
            })
            .collect();

        for (cell, (c_min, c_max)) in sec.cells.iter().zip(measured) {
            if cell.colspan == 1 {
                let c = cell.col;
                min_w[c] = min_w[c].max(c_min);
                max_w[c] = max_w[c].max(c_max);
                let cell_chrome = cell_horizontal_chrome(cell, is_collapse);
                match &cell.style.width {
                    SizeValue::Length(pt) => {
                        let w = match cell.style.box_sizing {
                            BoxSizing::BorderBox => pt.raw().max(cell_chrome),
                            BoxSizing::ContentBox => pt.raw().max(0.0) + cell_chrome,
                        };
                        spec_len[c] = Some(spec_len[c].map_or(w, |prev| prev.max(w)));
                    }
                    SizeValue::Percent(pct) => {
                        let p = pct.max(0.0);
                        spec_pct[c] = Some(spec_pct[c].map_or(p, |prev| prev.max(p)));
                    }
                    SizeValue::Calc(expr) if expr.is_percent_free() => {
                        let raw = expr.evaluate(Pt::ZERO).raw().max(0.0);
                        let w = match cell.style.box_sizing {
                            BoxSizing::BorderBox => raw.max(cell_chrome),
                            BoxSizing::ContentBox => raw + cell_chrome,
                        };
                        spec_len[c] = Some(spec_len[c].map_or(w, |prev| prev.max(w)));
                    }
                    SizeValue::Auto
                    | SizeValue::MinContent
                    | SizeValue::MaxContent
                    | SizeValue::FitContent
                    | SizeValue::Calc(_) => {}
                }
            } else {
                span_constraints.push(SpanConstraint {
                    col: cell.col,
                    colspan: cell.colspan,
                    min_w: c_min,
                    max_w: c_max,
                    spec_width: cell.style.width.clone(),
                    box_sizing: cell.style.box_sizing,
                    chrome: cell_horizontal_chrome(cell, is_collapse),
                });
            }
        }
    }

    // Apply colspan > 1 constraints in increasing span order.
    span_constraints.sort_by_key(|sc| sc.colspan);
    for sc in span_constraints {
        let end = (sc.col + sc.colspan).min(n);
        if end <= sc.col {
            continue;
        }
        let internal_gaps = spacing_h * ((end - sc.col).saturating_sub(1) as f32);

        let cur_min: f32 = min_w[sc.col..end].iter().sum::<f32>() + internal_gaps;
        if sc.min_w > cur_min {
            distribute_deficit(
                &mut min_w[sc.col..end],
                &max_w[sc.col..end],
                sc.min_w - cur_min,
            );
        }

        let target_max = match &sc.spec_width {
            SizeValue::Length(pt) => {
                let spec = match sc.box_sizing {
                    BoxSizing::BorderBox => pt.raw().max(sc.chrome),
                    BoxSizing::ContentBox => pt.raw().max(0.0) + sc.chrome,
                };
                sc.max_w.max(spec)
            }
            SizeValue::Calc(expr) if expr.is_percent_free() => {
                let raw = expr.evaluate(Pt::ZERO).raw().max(0.0);
                let spec = match sc.box_sizing {
                    BoxSizing::BorderBox => raw.max(sc.chrome),
                    BoxSizing::ContentBox => raw + sc.chrome,
                };
                sc.max_w.max(spec)
            }
            _ => sc.max_w,
        };
        let cur_max: f32 = max_w[sc.col..end].iter().sum::<f32>() + internal_gaps;
        if target_max > cur_max {
            let weights = max_w[sc.col..end].to_vec();
            distribute_deficit(&mut max_w[sc.col..end], &weights, target_max - cur_max);
        }

        // Ensure min_w <= max_w for each column in span.
        for c in sc.col..end {
            max_w[c] = max_w[c].max(min_w[c]);
        }
    }

    AutoColumnMetrics {
        min_w,
        max_w,
        spec_len,
        spec_pct,
    }
}

fn distribute_deficit(targets: &mut [f32], weights: &[f32], deficit: f32) {
    if targets.is_empty() || deficit <= 0.0 {
        return;
    }
    let total_weight: f32 = weights.iter().sum();
    if total_weight > 1e-4 {
        for (t, w) in targets.iter_mut().zip(weights.iter()) {
            *t += deficit * (*w / total_weight);
        }
    } else {
        let share = deficit / (targets.len() as f32);
        for t in targets.iter_mut() {
            *t += share;
        }
    }
}

/// Resolves table width, horizontal alignment (`margin: auto`), and all column widths.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn resolve_table_horizontal_geometry(
    table: &TableNode,
    container_x: Pt,
    container_width: Pt,
    override_box: Option<BoxOverride>,
    cache: &mut PreparedTableCache,
    font_cx: &mut ParleyFontContext,
    worker_sync: Option<&WorkerFontSync>,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> TableHorizontalGeometry {
    let zero_h = override_box.is_some_and(|o| o.zero_horizontal_margins);
    let clear_h_auto = override_box.is_some_and(|o| o.clear_horizontal_auto);
    let eff_margin_left = if zero_h {
        Pt::ZERO
    } else {
        table.style.margin.left
    };
    let eff_margin_right = if zero_h {
        Pt::ZERO
    } else {
        table.style.margin.right
    };
    let eff_margin_h = eff_margin_left.raw() + eff_margin_right.raw();
    let eff_margin_left_auto = !clear_h_auto && table.style.margin_left_auto();
    let eff_margin_right_auto = !clear_h_auto && table.style.margin_right_auto();

    let n = table.num_cols;
    let is_collapse = table.style.border_collapse == BorderCollapse::Collapse;
    let (spacing_h, spacing_v) = if is_collapse {
        (0.0, 0.0)
    } else {
        (
            table.style.border_spacing.0.raw().max(0.0),
            table.style.border_spacing.1.raw().max(0.0),
        )
    };

    let (outer_left_half, outer_right_half) = if is_collapse {
        compute_outer_vertical_half_borders(table)
    } else {
        (0.0, 0.0)
    };

    let non_col_chrome_h = if is_collapse {
        outer_left_half + outer_right_half
    } else {
        table.style.borders.widths().horizontal().raw()
            + table.style.padding.horizontal().raw()
            + spacing_h * ((n + 1) as f32)
    };

    let avail_border_box = (container_width.raw() - eff_margin_h).max(1.0);
    let table_border_pad_h = if is_collapse {
        outer_left_half + outer_right_half
    } else {
        table.style.borders.widths().horizontal().raw() + table.style.padding.horizontal().raw()
    };
    let explicit_table_w = override_box.and_then(|o| o.width).map(Pt::raw).or_else(|| {
        table.style.width.resolve(container_width).map(|w| {
            if is_collapse {
                w.raw() + table_border_pad_h
            } else {
                match table.style.box_sizing {
                    BoxSizing::BorderBox => w.raw().max(table_border_pad_h),
                    BoxSizing::ContentBox => w.raw() + table_border_pad_h,
                }
            }
        })
    });

    let (col_widths, resolved_table_w) =
        if table.style.table_layout == TableLayout::Fixed && explicit_table_w.is_some() {
            let target_outer = explicit_table_w.unwrap_or(avail_border_box).max(1.0);
            let target_inner = (target_outer - non_col_chrome_h).max(n as f32);
            let cols = solve_fixed_columns(table, target_inner, spacing_h, is_collapse);
            let sum_cols: f32 = cols.iter().sum();
            (cols, (sum_cols + non_col_chrome_h).max(target_outer))
        } else {
            let metrics = compute_auto_column_metrics(
                table,
                spacing_h,
                is_collapse,
                cache,
                font_cx,
                worker_sync,
                layout_cx,
            );
            let target_outer = explicit_table_w.unwrap_or(avail_border_box);
            let avail_inner = (target_outer - non_col_chrome_h).max(n as f32);
            let cols = solve_auto_columns(&metrics, avail_inner, explicit_table_w.is_some());
            let sum_cols: f32 = cols.iter().sum();
            (cols, sum_cols + non_col_chrome_h)
        };

    // Horizontal alignment honoring `margin-left: auto` / `margin-right: auto`.
    let table_x = if eff_margin_left_auto && eff_margin_right_auto {
        let slack = (container_width.raw() - resolved_table_w).max(0.0);
        Pt(container_x.raw() + slack * 0.5)
    } else if eff_margin_left_auto {
        let right_edge = container_x.raw() + container_width.raw() - eff_margin_right.raw();
        Pt((right_edge - resolved_table_w).max(container_x.raw()))
    } else {
        Pt(container_x.raw() + eff_margin_left.raw())
    };

    // Compute per-column starting X coordinates (left-to-right in LTR, right-to-left in RTL).
    let is_rtl = table.style.direction == pagedom_css::Direction::Rtl;
    let mut col_xs = vec![0.0_f32; n];
    let mut x_cursor = if is_collapse {
        table_x.raw() + outer_left_half
    } else {
        table_x.raw()
            + table.style.borders.left.effective_width().raw()
            + table.style.padding.left.raw()
            + spacing_h
    };
    if is_rtl {
        for c in (0..n).rev() {
            col_xs[c] = x_cursor;
            x_cursor += col_widths[c] + spacing_h;
        }
    } else {
        for (c, &w) in col_widths.iter().enumerate() {
            col_xs[c] = x_cursor;
            x_cursor += w + spacing_h;
        }
    }

    TableHorizontalGeometry {
        table_x,
        table_width: Pt(resolved_table_w),
        col_widths,
        col_xs,
        spacing_v,
        outer_left_half,
        outer_right_half,
        is_rtl,
    }
}

/// CSS 2.1 §17.5.2.1 Fixed Table Layout algorithm (`O(num_cols)`).
fn solve_fixed_columns(
    table: &TableNode,
    target_inner: f32,
    spacing_h: f32,
    is_collapse: bool,
) -> Vec<f32> {
    let n = table.num_cols;
    let mut widths: Vec<Option<f32>> = vec![None; n];

    // 1. Apply `<col>` widths.
    for (c, col) in table.cols.iter().enumerate().take(n) {
        if let Some(w) = col.width.resolve(Pt(target_inner)) {
            widths[c] = Some(w.raw().max(1.0));
        }
    }

    // 2. Apply first row cell widths (from first non-empty section).
    let first_section = table
        .header_sections
        .first()
        .or_else(|| table.body_sections.first())
        .or_else(|| table.footer_sections.first());

    if let Some(sec) = first_section {
        for cell in &sec.cells {
            if cell.row != 0 {
                continue;
            }
            if let Some(resolved) = cell.style.width.resolve(Pt(target_inner)) {
                let cell_chrome = cell_horizontal_chrome(cell, is_collapse);
                let total_w = match cell.style.box_sizing {
                    BoxSizing::BorderBox => resolved.raw().max(cell_chrome),
                    BoxSizing::ContentBox => resolved.raw() + cell_chrome,
                };
                if cell.colspan == 1 {
                    if widths[cell.col].is_none() {
                        widths[cell.col] = Some(total_w.max(1.0));
                    }
                } else {
                    let end = (cell.col + cell.colspan).min(n);
                    let span_len = end - cell.col;
                    if span_len > 0 {
                        let gaps = spacing_h * (span_len.saturating_sub(1) as f32);
                        let per_col = ((total_w - gaps) / (span_len as f32)).max(1.0);
                        for slot in &mut widths[cell.col..end] {
                            if slot.is_none() {
                                *slot = Some(per_col);
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Distribute remaining width equally among `auto` columns.
    let mut fixed_sum = 0.0_f32;
    let mut auto_count = 0_usize;
    for w in &widths {
        if let Some(v) = w {
            fixed_sum += *v;
        } else {
            auto_count += 1;
        }
    }

    let mut out = vec![0.0_f32; n];
    if auto_count > 0 {
        let auto_w = ((target_inner - fixed_sum) / (auto_count as f32)).max(1.0);
        for (i, w) in widths.iter().enumerate() {
            out[i] = w.unwrap_or(auto_w);
        }
    } else {
        for (i, w) in widths.iter().enumerate() {
            out[i] = w.unwrap_or(1.0);
        }
        // If all columns are fixed and sum < target_inner, expand proportionally.
        if fixed_sum < target_inner && fixed_sum > 1e-4 {
            let scale = target_inner / fixed_sum;
            for w in &mut out {
                *w *= scale;
            }
        }
    }
    out
}

/// CSS 2.1 §17.5.2.2 Automatic Table Layout column solver.
fn solve_auto_columns(
    m: &AutoColumnMetrics,
    avail_inner: f32,
    has_explicit_table_width: bool,
) -> Vec<f32> {
    let n = m.min_w.len();
    if n == 0 {
        return Vec::new();
    }

    // Preferred width per column: honor explicit percentage or length, clamped >= min_w.
    let mut pref_w = vec![0.0_f32; n];
    let mut is_fixed = vec![false; n];
    for c in 0..n {
        if let Some(pct) = m.spec_pct[c] {
            pref_w[c] = ((pct / 100.0) * avail_inner).max(m.min_w[c]);
            is_fixed[c] = true;
        } else if let Some(len) = m.spec_len[c] {
            pref_w[c] = len.max(m.min_w[c]);
            is_fixed[c] = true;
        } else {
            pref_w[c] = m.max_w[c].max(m.min_w[c]);
        }
    }

    let sum_min: f32 = m.min_w.iter().sum();
    let sum_pref: f32 = pref_w.iter().sum();

    if sum_min >= avail_inner {
        // Content minimum exceeds available width: scale down gently so table stays on page.
        if sum_min > 1e-4 {
            let scale = avail_inner / sum_min;
            return m.min_w.iter().map(|&w| (w * scale).max(1.0)).collect();
        }
        return vec![(avail_inner / (n as f32)).max(1.0); n];
    }

    if sum_pref <= avail_inner {
        if !has_explicit_table_width {
            // `width: auto` shrinks to fit its preferred content width.
            return pref_w.iter().map(|&w| w.max(1.0)).collect();
        }
        // Explicit width (e.g. `width: 100%`): distribute surplus to non-fixed columns first.
        let surplus = avail_inner - sum_pref;
        let mut out = pref_w;
        let flex_indices: Vec<usize> = (0..n).filter(|&c| !is_fixed[c]).collect();
        let target_indices: Vec<usize> = if flex_indices.is_empty() {
            (0..n).collect()
        } else {
            flex_indices
        };
        let weight_sum: f32 = target_indices.iter().map(|&c| out[c]).sum();
        if weight_sum > 1e-4 {
            for &c in &target_indices {
                out[c] += surplus * (out[c] / weight_sum);
            }
        } else {
            let share = surplus / (target_indices.len() as f32);
            for &c in &target_indices {
                out[c] += share;
            }
        }
        return out.into_iter().map(|w| w.max(1.0)).collect();
    }

    // `sum_min < avail_inner < sum_pref`: interpolate between min_w and pref_w.
    // First satisfy fixed/percentage columns up to their preferred width if room allows,
    // then distribute remaining slack proportionally to `(pref_w - min_w)` across auto columns.
    let mut out = m.min_w.clone();
    let mut remaining = avail_inner - sum_min;

    let fixed_extra_need: f32 = (0..n)
        .filter(|&c| is_fixed[c])
        .map(|c| (pref_w[c] - m.min_w[c]).max(0.0))
        .sum();
    if fixed_extra_need > 1e-4 {
        let ratio = (remaining / fixed_extra_need).min(1.0);
        for c in 0..n {
            if is_fixed[c] {
                let add = (pref_w[c] - m.min_w[c]).max(0.0) * ratio;
                out[c] += add;
                remaining -= add;
            }
        }
    }

    if remaining > 1e-4 {
        let auto_extra_need: f32 = (0..n)
            .filter(|&c| !is_fixed[c])
            .map(|c| (pref_w[c] - m.min_w[c]).max(0.0))
            .sum();
        if auto_extra_need > 1e-4 {
            let ratio = (remaining / auto_extra_need).min(1.0);
            for c in 0..n {
                if !is_fixed[c] {
                    out[c] += (pref_w[c] - m.min_w[c]).max(0.0) * ratio;
                }
            }
        }
    }

    out.into_iter().map(|w| w.max(1.0)).collect()
}

fn compute_outer_vertical_half_borders(table: &TableNode) -> (f32, f32) {
    let mut max_left = table.style.borders.left.effective_width().raw();
    let mut max_right = table.style.borders.right.effective_width().raw();

    if let Some(first_col) = table.cols.first() {
        max_left = max_left.max(first_col.borders.left.effective_width().raw());
    }
    if table.cols.len() >= table.num_cols
        && let Some(last_col) = table.cols.get(table.num_cols.saturating_sub(1))
    {
        max_right = max_right.max(last_col.borders.right.effective_width().raw());
    }

    for sec in table
        .header_sections
        .iter()
        .chain(table.body_sections.iter())
        .chain(table.footer_sections.iter())
    {
        max_left = max_left.max(sec.style.borders.left.effective_width().raw());
        max_right = max_right.max(sec.style.borders.right.effective_width().raw());
        for row in &sec.rows {
            max_left = max_left.max(row.style.borders.left.effective_width().raw());
            max_right = max_right.max(row.style.borders.right.effective_width().raw());
        }
        for cell in &sec.cells {
            if cell.col == 0 {
                max_left = max_left.max(cell.style.borders.left.effective_width().raw());
            }
            if cell.col + cell.colspan >= table.num_cols {
                max_right = max_right.max(cell.style.borders.right.effective_width().raw());
            }
        }
    }

    (max_left * 0.5, max_right * 0.5)
}

// ============================================================================
// Cell Layout & Row Height Resolution (with `rowspan`)
// ============================================================================

/// Pre-laid-out content for a single cell (fragments positioned relative to `(0, 0)`).
#[derive(Debug, Clone)]
struct LaidOutCell {
    content_height: f32,
    fragments: Vec<Fragment>,
}

/// Fully measured section ready for pagination or unpaginated emission.
struct LaidOutSection {
    row_heights: Vec<f32>,
    cells: Vec<LaidOutCell>,
    /// Atomic rowspan-safe clusters of rows `[start_row..end_row]` within this section.
    clusters: Vec<(usize, usize)>,
}

impl LaidOutSection {
    fn total_height(&self, spacing_v: f32) -> f32 {
        let rows_sum: f32 = self.row_heights.iter().sum();
        let internal_gaps = spacing_v * (self.row_heights.len().saturating_sub(1) as f32);
        rows_sum + internal_gaps
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn layout_section_cells(
    section: &TableSection,
    kind: SectionKind,
    section_idx: usize,
    geom: &TableHorizontalGeometry,
    is_collapse: bool,
    cache: &mut PreparedTableCache,
    font_cx: &mut ParleyFontContext,
    worker_sync: Option<&WorkerFontSync>,
    layout_cx: &mut LayoutContext<TextBrush>,
    mut collector: Option<&mut crate::ContainerSizeCollector>,
) -> LaidOutSection {
    let cache_slice = cache.section_slice_mut(kind, section_idx);
    let compute_cell = |cell: &TableCell,
                        slot: &mut CachedCell,
                        fc: &mut ParleyFontContext,
                        lc: &mut LayoutContext<TextBrush>,
                        cell_collector: Option<&mut crate::ContainerSizeCollector>|
     -> (LaidOutCell, f32) {
        let (_, span_w) = geom.cell_span_bounds(cell.col, cell.colspan);
        let bw = cell.style.borders.widths();
        let (inset_left, inset_right, inset_top, inset_bottom) = if is_collapse {
            (
                bw.left.raw() * 0.5 + cell.style.padding.left.raw(),
                bw.right.raw() * 0.5 + cell.style.padding.right.raw(),
                bw.top.raw() * 0.5 + cell.style.padding.top.raw(),
                bw.bottom.raw() * 0.5 + cell.style.padding.bottom.raw(),
            )
        } else {
            (
                bw.left.raw() + cell.style.padding.left.raw(),
                bw.right.raw() + cell.style.padding.right.raw(),
                bw.top.raw() + cell.style.padding.top.raw(),
                bw.bottom.raw() + cell.style.padding.bottom.raw(),
            )
        };
        let inner_w = Pt((span_w - inset_left - inset_right).max(1.0));
        // Consume `CachedCell` in-place so `parley::Layout` drops immediately on this worker thread.
        let owned_cached = std::mem::replace(slot, CachedCell::Complex);
        let laid = layout_single_cell(cell, inner_w, owned_cached, fc, lc, cell_collector);
        let total_cell_h = laid.content_height + inset_top + inset_bottom;
        (laid, total_cell_h)
    };

    #[cfg(not(feature = "parallel"))]
    let _ = worker_sync;
    #[cfg(feature = "parallel")]
    let cell_results: Vec<(LaidOutCell, f32)> = if section.cells.len() >= PARALLEL_CELLS_THRESHOLD
        && let Some(ws) = worker_sync
    {
        let threads = rayon::current_num_threads().max(1);
        let chunk_size = (section.cells.len() / (threads * 2)).max(64);
        let record_containers = collector.is_some();
        let chunk_vecs: Vec<_> = section
            .cells
            .par_chunks(chunk_size)
            .zip(cache_slice.par_chunks_mut(chunk_size))
            .map(|(cell_chunk, slot_chunk)| {
                ws.with_contexts(|fc, lc| {
                    let mut local_collector =
                        record_containers.then(crate::ContainerSizeCollector::new);
                    let items: Vec<_> = cell_chunk
                        .iter()
                        .zip(slot_chunk.iter_mut())
                        .map(|(cell, slot)| {
                            compute_cell(cell, slot, fc, lc, local_collector.as_mut())
                        })
                        .collect();
                    (items, local_collector)
                })
            })
            .collect();
        let mut flat = Vec::with_capacity(section.cells.len());
        for (chunk, local_collector) in chunk_vecs {
            flat.extend(chunk);
            if let (Some(dst), Some(src)) = (collector.as_deref_mut(), local_collector) {
                dst.extend_from(src);
            }
        }
        flat
    } else {
        section
            .cells
            .iter()
            .zip(cache_slice.iter_mut())
            .map(|(cell, slot)| {
                compute_cell(cell, slot, font_cx, layout_cx, collector.as_deref_mut())
            })
            .collect()
    };
    #[cfg(not(feature = "parallel"))]
    let cell_results: Vec<(LaidOutCell, f32)> = section
        .cells
        .iter()
        .zip(cache_slice.iter_mut())
        .map(|(cell, slot)| compute_cell(cell, slot, font_cx, layout_cx, collector.as_deref_mut()))
        .collect();

    let mut laid_out_cells = Vec::with_capacity(section.cells.len());
    let mut row_heights = vec![0.0_f32; section.rows.len()];
    let mut spanning_cells: Vec<(usize, f32)> = Vec::new();

    for ((cell_idx, cell), (laid, total_cell_h)) in
        section.cells.iter().enumerate().zip(cell_results)
    {
        laid_out_cells.push(laid);
        if cell.rowspan == 1 {
            row_heights[cell.row] = row_heights[cell.row].max(total_cell_h);
        } else {
            spanning_cells.push((cell_idx, total_cell_h));
        }
    }

    // Resolve `rowspan > 1` cell heights in increasing rowspan order.
    spanning_cells.sort_by_key(|&(idx, _)| section.cells[idx].rowspan);
    for (cell_idx, needed_h) in spanning_cells {
        let cell = &section.cells[cell_idx];
        let end_r = (cell.row + cell.rowspan).min(row_heights.len());
        if end_r <= cell.row {
            continue;
        }
        let internal_gaps = geom.spacing_v * ((end_r - cell.row).saturating_sub(1) as f32);
        let current_h: f32 = row_heights[cell.row..end_r].iter().sum::<f32>() + internal_gaps;
        if needed_h > current_h {
            let weights = row_heights[cell.row..end_r].to_vec();
            distribute_deficit(
                &mut row_heights[cell.row..end_r],
                &weights,
                needed_h - current_h,
            );
        }
    }

    let clusters = compute_rowspan_clusters(section);

    LaidOutSection {
        row_heights,
        cells: laid_out_cells,
        clusters,
    }
}

/// Partition rows into contiguous atomic clusters so `rowspan` cells are never
/// torn across a page break (unless a single cluster exceeds a full page).
fn compute_rowspan_clusters(section: &TableSection) -> Vec<(usize, usize)> {
    let n = section.rows.len();
    if n == 0 {
        return Vec::new();
    }
    let mut row_max_end: Vec<usize> = (0..n).map(|r| r + 1).collect();
    for cell in &section.cells {
        let end = (cell.row + cell.rowspan).min(n);
        if cell.row < n {
            row_max_end[cell.row] = row_max_end[cell.row].max(end);
        }
    }

    let mut clusters = Vec::new();
    let mut cluster_start = 0_usize;
    let mut reach = 0_usize;
    for (r, &end) in row_max_end.iter().enumerate() {
        reach = reach.max(end);
        if r + 1 >= reach {
            clusters.push((cluster_start, r + 1));
            cluster_start = r + 1;
        }
    }
    if cluster_start < n {
        clusters.push((cluster_start, n));
    }
    clusters
}

fn layout_single_cell(
    cell: &TableCell,
    inner_width: Pt,
    cached: CachedCell,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
    mut collector: Option<&mut crate::ContainerSizeCollector>,
) -> LaidOutCell {
    if let CachedCell::SimpleInline(mut prepared) = cached {
        let lines = prepared.break_lines(inner_width);
        let mut y = 0.0_f32;
        let mut fragments = Vec::with_capacity(lines.len());
        for line in lines {
            let h = line.height.raw();
            fragments.push(Fragment {
                rect: Rect {
                    x: Pt::ZERO,
                    y: Pt(y),
                    width: inner_width,
                    height: line.height,
                },
                kind: FragmentKind::TextLine {
                    runs: line.runs,
                    baseline: line.baseline,
                },
                tag: cell.content.tag,
            });
            y += h;
        }
        if cell.style.container_type() != pagedom_css::ContainerType::Normal
            && let Some(c) = collector.as_deref_mut()
        {
            c.record(cell.content.node_id, &cell.style, inner_width, Pt(y));
        }
        return LaidOutCell {
            content_height: y,
            fragments,
        };
    }

    let (height, fragments) = layout_unpaginated_children(
        &cell.content.children,
        Pt::ZERO,
        inner_width,
        font_cx,
        layout_cx,
        collector.as_deref_mut(),
    );
    if cell.style.container_type() != pagedom_css::ContainerType::Normal
        && let Some(c) = collector
    {
        c.record(cell.content.node_id, &cell.style, inner_width, Pt(height));
    }
    LaidOutCell {
        content_height: height,
        fragments,
    }
}

/// Unpaginated block/inline/nested-table flow relative to `(origin_x, 0.0)`.
pub(crate) fn layout_unpaginated_children(
    children: &[BlockChild],
    origin_x: Pt,
    width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
    collector: Option<&mut crate::ContainerSizeCollector>,
) -> (f32, Vec<Fragment>) {
    layout_unpaginated_children_iter(
        children.iter(),
        origin_x,
        width,
        font_cx,
        layout_cx,
        collector,
    )
}

#[allow(clippy::too_many_lines)]
pub(crate) fn layout_unpaginated_children_iter<'a>(
    children: impl IntoIterator<Item = &'a BlockChild>,
    origin_x: Pt,
    width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
    mut collector: Option<&mut crate::ContainerSizeCollector>,
) -> (f32, Vec<Fragment>) {
    let mut cursor_y = 0.0_f32;
    let mut pending_margin = Pt::ZERO;
    let mut has_prev = false;
    let mut out = Vec::new();

    for child in children {
        match child {
            BlockChild::RunningElement { .. } => {}
            BlockChild::Inline {
                items, style, tag, ..
            } => {
                let lines = shape_inline_items(items, style, width, font_cx, layout_cx);
                if lines.is_empty() {
                    continue;
                }
                if has_prev && pending_margin.raw() > 0.0 {
                    cursor_y += pending_margin.raw();
                    pending_margin = Pt::ZERO;
                }
                for line in lines {
                    let h = line.height.raw();
                    out.push(Fragment {
                        rect: Rect {
                            x: origin_x,
                            y: Pt(cursor_y),
                            width,
                            height: line.height,
                        },
                        kind: FragmentKind::TextLine {
                            runs: line.runs,
                            baseline: line.baseline,
                        },
                        tag: *tag,
                    });
                    cursor_y += h;
                }
                has_prev = true;
            }
            BlockChild::Block(block) => {
                if matches!(
                    block.style.position(),
                    pagedom_css::Position::Absolute | pagedom_css::Position::Fixed
                ) {
                    continue;
                }
                if has_prev {
                    cursor_y += collapse_margins(pending_margin, block.style.margin.top).raw();
                } else {
                    cursor_y += block.style.margin.top.raw();
                }

                let bx = Pt(origin_x.raw() + block.style.margin.left.raw());
                let bw_box = Pt((width.raw() - block.style.margin.horizontal().raw()).max(1.0));
                let b_edges = block.style.borders.widths();
                let inner_x = Pt(bx.raw() + b_edges.left.raw() + block.style.padding.left.raw());
                let inner_w = Pt((bw_box.raw()
                    - b_edges.horizontal().raw()
                    - block.style.padding.horizontal().raw())
                .max(1.0));
                let top_chrome = b_edges.top.raw() + block.style.padding.top.raw();
                let bottom_chrome = b_edges.bottom.raw() + block.style.padding.bottom.raw();

                let box_top = cursor_y;
                let (inner_h, mut inner_frags) = if block.is_hr {
                    (1.0, Vec::new())
                } else {
                    layout_unpaginated_children(
                        &block.children,
                        inner_x,
                        inner_w,
                        font_cx,
                        layout_cx,
                        collector.as_deref_mut(),
                    )
                };
                let natural_box_h = top_chrome + inner_h + bottom_chrome;
                let box_h = resolve_block_target_height(
                    &block.style,
                    natural_box_h,
                    top_chrome + bottom_chrome,
                );
                if block.style.container_type() != pagedom_css::ContainerType::Normal
                    && let Some(c) = collector.as_deref_mut()
                {
                    let content_h = Pt((box_h - top_chrome - bottom_chrome).max(0.0));
                    c.record(block.node_id, &block.style, inner_w, content_h);
                }

                translate_fragments(&mut inner_frags, 0.0, box_top + top_chrome);

                // Resolve `position: absolute` children if this unpaginated block is `position: relative`.
                if *block.style.position() == pagedom_css::Position::Relative {
                    let abs_children: Vec<(usize, &BlockChild)> = block
                        .children
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| {
                            crate::positioned::child_style(c)
                                .is_some_and(|s| *s.position() == pagedom_css::Position::Absolute)
                        })
                        .collect();
                    if !abs_children.is_empty() {
                        let pad_box = Rect {
                            x: Pt(bx.raw() + b_edges.left.raw()),
                            y: Pt(box_top + b_edges.top.raw()),
                            width: Pt((bw_box.raw() - b_edges.horizontal().raw()).max(0.0)),
                            height: Pt((box_h - b_edges.vertical().raw()).max(0.0)),
                        };
                        let mut neg_g = Vec::new();
                        let mut pos_g = Vec::new();
                        for (ord, abs_ch) in abs_children {
                            let (z, frags, _) = crate::positioned::layout_nested_out_of_flow_box(
                                abs_ch,
                                pad_box,
                                inner_x,
                                Pt(box_top + top_chrome),
                                font_cx,
                                layout_cx,
                                collector.as_deref_mut(),
                            );
                            let grp = crate::positioned::LayeredGroup {
                                z_index: z,
                                dom_order: ord,
                                fragments: frags,
                            };
                            if z < 0 {
                                neg_g.push(grp);
                            } else {
                                pos_g.push(grp);
                            }
                        }
                        neg_g.sort_by_key(|g| (g.z_index, g.dom_order));
                        pos_g.sort_by_key(|g| (g.z_index, g.dom_order));
                        let mut combined = Vec::new();
                        for g in neg_g {
                            combined.extend(g.fragments);
                        }
                        combined.extend(inner_frags);
                        for g in pos_g {
                            combined.extend(g.fragments);
                        }
                        inner_frags = combined;
                    }
                }

                let box_rect = Rect {
                    x: bx,
                    y: Pt(box_top),
                    width: bw_box,
                    height: Pt(box_h),
                };
                let mut box_frags = Vec::new();
                wrap_unpaginated_box(
                    box_rect,
                    &block.style,
                    &block.background_layers,
                    inner_frags,
                    &mut box_frags,
                );
                if *block.style.position() == pagedom_css::Position::Relative {
                    let (dx, dy) =
                        crate::positioned::resolve_relative_offset(&block.style, width, Pt(box_h));
                    if dx != 0.0 || dy != 0.0 {
                        translate_fragments(&mut box_frags, dx, dy);
                    }
                }
                out.extend(box_frags);

                cursor_y += box_h;
                pending_margin = block.style.margin.bottom;
                has_prev = true;
            }
            BlockChild::FlexGrid(fg) => {
                if has_prev {
                    cursor_y += collapse_margins(pending_margin, fg.style.margin.top).raw();
                } else {
                    cursor_y += fg.style.margin.top.raw();
                }

                let (fg_h, mut fg_frags) = layout_unpaginated_flex_grid(
                    fg,
                    origin_x,
                    width,
                    font_cx,
                    layout_cx,
                    collector.as_deref_mut(),
                );
                translate_fragments(&mut fg_frags, 0.0, cursor_y);
                out.extend(fg_frags);

                cursor_y += fg_h;
                pending_margin = fg.style.margin.bottom;
                has_prev = true;
            }
            BlockChild::Table(nested_table) => {
                if has_prev {
                    cursor_y +=
                        collapse_margins(pending_margin, nested_table.style.margin.top).raw();
                } else {
                    cursor_y += nested_table.style.margin.top.raw();
                }

                let (t_h, mut t_frags) = layout_unpaginated_table(
                    nested_table,
                    origin_x,
                    width,
                    font_cx,
                    layout_cx,
                    collector.as_deref_mut(),
                );
                translate_fragments(&mut t_frags, 0.0, cursor_y);
                out.extend(t_frags);

                cursor_y += t_h;
                pending_margin = nested_table.style.margin.bottom;
                has_prev = true;
            }
            BlockChild::Replaced(replaced) => {
                if has_prev {
                    cursor_y += collapse_margins(pending_margin, replaced.style.margin.top).raw();
                } else {
                    cursor_y += replaced.style.margin.top.raw();
                }

                let (r_h, mut r_frags) = layout_replaced_unpaginated(replaced, origin_x, width);
                translate_fragments(&mut r_frags, 0.0, cursor_y);
                out.extend(r_frags);

                cursor_y += r_h;
                pending_margin = replaced.style.margin.bottom;
                has_prev = true;
            }
        }
    }

    (cursor_y, out)
}

pub(crate) fn translate_fragments(fragments: &mut [Fragment], dx: f32, dy: f32) {
    for frag in fragments {
        frag.rect.x = Pt(frag.rect.x.raw() + dx);
        frag.rect.y = Pt(frag.rect.y.raw() + dy);
        match &mut frag.kind {
            FragmentKind::Image {
                clip_rect: Some(clip),
                ..
            } => {
                clip.x = Pt(clip.x.raw() + dx);
                clip.y = Pt(clip.y.raw() + dy);
            }
            FragmentKind::PushTransform(mat) => {
                // M_new = T(dx, dy) * M * T(-dx, -dy)
                let (m00, m10, m01, m11) = (mat[0], mat[1], mat[2], mat[3]);
                mat[4] = mat[4] + dx - (m00 * dx + m01 * dy);
                mat[5] = mat[5] + dy - (m10 * dx + m11 * dy);
            }
            _ => {}
        }
    }
}

/// Lays out a nested table completely inside a cell (unpaginated, relative to `y = 0`).
pub(crate) fn layout_unpaginated_table(
    table: &TableNode,
    container_x: Pt,
    container_width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
    collector: Option<&mut crate::ContainerSizeCollector>,
) -> (f32, Vec<Fragment>) {
    layout_unpaginated_table_with_override(
        table,
        container_x,
        container_width,
        None,
        font_cx,
        layout_cx,
        collector,
    )
}

pub(crate) fn layout_unpaginated_table_with_override(
    table: &TableNode,
    container_x: Pt,
    container_width: Pt,
    override_box: Option<BoxOverride>,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
    mut collector: Option<&mut crate::ContainerSizeCollector>,
) -> (f32, Vec<Fragment>) {
    if table.num_cols == 0 {
        return (0.0, Vec::new());
    }
    let is_collapse = table.style.border_collapse == BorderCollapse::Collapse;
    let mut cache = PreparedTableCache::new_empty(table);
    let geom = resolve_table_horizontal_geometry(
        table,
        container_x,
        container_width,
        override_box,
        &mut cache,
        font_cx,
        None,
        layout_cx,
    );
    let mut laid = layout_all_sections(
        table,
        &geom,
        is_collapse,
        &mut cache,
        font_cx,
        None,
        layout_cx,
        collector.as_deref_mut(),
    );

    let mut slice_rows = Vec::new();
    append_section_slice_rows(&table.header_sections, SectionKind::Header, &mut slice_rows);
    append_section_slice_rows(&table.body_sections, SectionKind::Body, &mut slice_rows);
    append_section_slice_rows(&table.footer_sections, SectionKind::Footer, &mut slice_rows);

    let mut out = Vec::new();
    let mut y = 0.0_f32;

    for cap in &table.top_captions {
        let (h, mut frags) = layout_unpaginated_children(
            &[BlockChild::Block(cap.clone())],
            geom.table_x,
            geom.table_width,
            font_cx,
            layout_cx,
            collector.as_deref_mut(),
        );
        translate_fragments(&mut frags, 0.0, y);
        out.extend(frags);
        y += h;
    }

    let slice_h = emit_table_slice(
        table,
        &mut laid,
        &geom,
        &slice_rows,
        y,
        true,
        true,
        &mut out,
    );
    y += slice_h;

    for cap in &table.bottom_captions {
        let (h, mut frags) = layout_unpaginated_children(
            &[BlockChild::Block(cap.clone())],
            geom.table_x,
            geom.table_width,
            font_cx,
            layout_cx,
            collector.as_deref_mut(),
        );
        translate_fragments(&mut frags, 0.0, y);
        out.extend(frags);
        y += h;
    }

    (y, out)
}

// ============================================================================
// Collapsed Border Resolution (CSS 2.1 §17.6.2.1)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BorderOrigin {
    Table = 1,
    Column = 2,
    RowGroup = 3,
    Row = 4,
    Cell = 5,
}

#[derive(Debug, Clone, Copy)]
struct BorderCandidate {
    side: BorderSide,
    origin: BorderOrigin,
}

impl Default for BorderCandidate {
    fn default() -> Self {
        Self {
            side: BorderSide::default(),
            origin: BorderOrigin::Table,
        }
    }
}

const fn style_priority(style: BorderStyle) -> u8 {
    match style {
        BorderStyle::None => 0,
        BorderStyle::Dotted => 1,
        BorderStyle::Dashed => 2,
        BorderStyle::Solid => 3,
        BorderStyle::Double => 4,
        BorderStyle::Hidden => 5,
    }
}

/// CSS 2.1 §17.6.2.1 border conflict resolution.
///
/// `a` is assumed to precede `b` spatially (top before bottom, left before right)
/// so ties resolve to `a` (top/left wins in LTR).
fn resolve_border_conflict(a: BorderCandidate, b: BorderCandidate) -> BorderCandidate {
    if a.side.style == BorderStyle::Hidden {
        return a;
    }
    if b.side.style == BorderStyle::Hidden {
        return b;
    }
    if a.side.style == BorderStyle::None {
        return b;
    }
    if b.side.style == BorderStyle::None {
        return a;
    }

    let aw = a.side.effective_width().raw();
    let bw = b.side.effective_width().raw();
    if (aw - bw).abs() > 1e-4 {
        return if aw > bw { a } else { b };
    }

    let a_rank = style_priority(a.side.style);
    let b_rank = style_priority(b.side.style);
    if a_rank != b_rank {
        return if a_rank > b_rank { a } else { b };
    }

    if a.origin != b.origin {
        return if a.origin > b.origin { a } else { b };
    }

    // Tie: `a` (top/left) wins.
    a
}

/// Reference to one row included in a page's visible table slice.
#[derive(Debug, Clone, Copy)]
struct SliceRowRef {
    kind: SectionKind,
    section_idx: usize,
    row_idx: usize,
    is_section_first: bool,
    is_section_last: bool,
}

struct CollapsedGrid {
    /// `(R + 1) x C` horizontal border segments on grid lines `0..=R`.
    h_edges: Vec<Vec<BorderSide>>,
    /// `R x (C + 1)` vertical border segments on grid lines `0..=C`.
    v_edges: Vec<Vec<BorderSide>>,
    /// Max stroke width on each horizontal grid line `0..=R`.
    h_line_w: Vec<f32>,
}

#[allow(clippy::too_many_lines)]
fn resolve_collapsed_grid(
    table: &TableNode,
    slice_rows: &[SliceRowRef],
    include_table_top: bool,
    include_table_bottom: bool,
) -> CollapsedGrid {
    let r_count = slice_rows.len();
    let c_count = table.num_cols;

    let mut h_edges = vec![vec![BorderSide::default(); c_count]; r_count + 1];
    let mut v_edges = vec![vec![BorderSide::default(); c_count + 1]; r_count];

    let cell_at = |sr: usize, col: usize| -> Option<(&TableSection, usize, &TableCell)> {
        let rref = slice_rows[sr];
        let sec = get_section(table, rref.kind, rref.section_idx);
        let cell_idx = sec.grid[rref.row_idx].get(col).copied().flatten()?;
        Some((sec, cell_idx, &sec.cells[cell_idx]))
    };

    // 1. Horizontal edges: `r` from `0..=r_count`, `c` from `0..c_count`.
    for (r, h_row) in h_edges.iter_mut().enumerate() {
        for (c, edge_slot) in h_row.iter_mut().enumerate() {
            // Check if the exact same cell spans across grid line `r` at column `c`.
            if r > 0 && r < r_count {
                let above_ref = slice_rows[r - 1];
                let below_ref = slice_rows[r];
                if above_ref.kind == below_ref.kind
                    && above_ref.section_idx == below_ref.section_idx
                    && let (Some((_, idx_a, _)), Some((_, idx_b, _))) =
                        (cell_at(r - 1, c), cell_at(r, c))
                    && idx_a == idx_b
                {
                    // Internal horizontal grid line inside a `rowspan > 1` cell: no border.
                    continue;
                }
            }

            let mut best = BorderCandidate::default();

            // Above cell bottom border.
            if r > 0
                && let Some((_, _, cell_above)) = cell_at(r - 1, c)
            {
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: cell_above.style.borders.bottom,
                        origin: BorderOrigin::Cell,
                    },
                );
            }
            // Below cell top border.
            if r < r_count
                && let Some((_, _, cell_below)) = cell_at(r, c)
            {
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: cell_below.style.borders.top,
                        origin: BorderOrigin::Cell,
                    },
                );
            }

            // Above row & row-group bottom border.
            if r > 0 {
                let rref = slice_rows[r - 1];
                let sec = get_section(table, rref.kind, rref.section_idx);
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: sec.rows[rref.row_idx].style.borders.bottom,
                        origin: BorderOrigin::Row,
                    },
                );
                if rref.is_section_last || r == r_count {
                    best = resolve_border_conflict(
                        best,
                        BorderCandidate {
                            side: sec.style.borders.bottom,
                            origin: BorderOrigin::RowGroup,
                        },
                    );
                }
            }

            // Below row & row-group top border.
            if r < r_count {
                let rref = slice_rows[r];
                let sec = get_section(table, rref.kind, rref.section_idx);
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: sec.rows[rref.row_idx].style.borders.top,
                        origin: BorderOrigin::Row,
                    },
                );
                if rref.is_section_first || r == 0 {
                    best = resolve_border_conflict(
                        best,
                        BorderCandidate {
                            side: sec.style.borders.top,
                            origin: BorderOrigin::RowGroup,
                        },
                    );
                }
            }

            // Column & table outer horizontal edges.
            if r == 0 && include_table_top {
                if let Some(col_def) = table.cols.get(c) {
                    best = resolve_border_conflict(
                        best,
                        BorderCandidate {
                            side: col_def.borders.top,
                            origin: BorderOrigin::Column,
                        },
                    );
                }
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: table.style.borders.top,
                        origin: BorderOrigin::Table,
                    },
                );
            }
            if r == r_count && include_table_bottom {
                if let Some(col_def) = table.cols.get(c) {
                    best = resolve_border_conflict(
                        best,
                        BorderCandidate {
                            side: col_def.borders.bottom,
                            origin: BorderOrigin::Column,
                        },
                    );
                }
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: table.style.borders.bottom,
                        origin: BorderOrigin::Table,
                    },
                );
            }

            *edge_slot = best.side;
        }
    }

    // 2. Vertical edges: `r` from `0..r_count`, `c` from `0..=c_count`.
    for (r, v_row) in v_edges.iter_mut().enumerate() {
        let rref = slice_rows[r];
        let sec = get_section(table, rref.kind, rref.section_idx);
        for (c, edge_slot) in v_row.iter_mut().enumerate() {
            // Check if the exact same cell spans across grid line `c` in row `r`.
            if c > 0
                && c < c_count
                && let (Some((_, idx_l, _)), Some((_, idx_r, _))) =
                    (cell_at(r, c - 1), cell_at(r, c))
                && idx_l == idx_r
            {
                // Internal vertical grid line inside a `colspan > 1` cell: no border.
                continue;
            }

            let mut best = BorderCandidate::default();

            // Left cell right border.
            if c > 0
                && let Some((_, _, cell_left)) = cell_at(r, c - 1)
            {
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: cell_left.style.borders.right,
                        origin: BorderOrigin::Cell,
                    },
                );
            }
            // Right cell left border.
            if c < c_count
                && let Some((_, _, cell_right)) = cell_at(r, c)
            {
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: cell_right.style.borders.left,
                        origin: BorderOrigin::Cell,
                    },
                );
            }

            // Column borders.
            if c > 0
                && let Some(col_left) = table.cols.get(c - 1)
            {
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: col_left.borders.right,
                        origin: BorderOrigin::Column,
                    },
                );
            }
            if c < c_count
                && let Some(col_right) = table.cols.get(c)
            {
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: col_right.borders.left,
                        origin: BorderOrigin::Column,
                    },
                );
            }

            // Outer left/right row, row-group, and table borders.
            if c == 0 {
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: sec.rows[rref.row_idx].style.borders.left,
                        origin: BorderOrigin::Row,
                    },
                );
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: sec.style.borders.left,
                        origin: BorderOrigin::RowGroup,
                    },
                );
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: table.style.borders.left,
                        origin: BorderOrigin::Table,
                    },
                );
            }
            if c == c_count {
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: sec.rows[rref.row_idx].style.borders.right,
                        origin: BorderOrigin::Row,
                    },
                );
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: sec.style.borders.right,
                        origin: BorderOrigin::RowGroup,
                    },
                );
                best = resolve_border_conflict(
                    best,
                    BorderCandidate {
                        side: table.style.borders.right,
                        origin: BorderOrigin::Table,
                    },
                );
            }

            *edge_slot = best.side;
        }
    }

    let h_line_w: Vec<f32> = h_edges
        .iter()
        .map(|row| {
            row.iter()
                .map(|s| s.effective_width().raw())
                .fold(0.0_f32, f32::max)
        })
        .collect();

    CollapsedGrid {
        h_edges,
        v_edges,
        h_line_w,
    }
}

// ============================================================================
// Slice Emission (Backgrounds, Cell Content, Borders)
// ============================================================================

struct AllLaidOutSections {
    header: Vec<LaidOutSection>,
    body: Vec<LaidOutSection>,
    footer: Vec<LaidOutSection>,
}

impl AllLaidOutSections {
    fn get(&self, kind: SectionKind, idx: usize) -> &LaidOutSection {
        match kind {
            SectionKind::Header => &self.header[idx],
            SectionKind::Body => &self.body[idx],
            SectionKind::Footer => &self.footer[idx],
        }
    }

    fn get_mut(&mut self, kind: SectionKind, idx: usize) -> &mut LaidOutSection {
        match kind {
            SectionKind::Header => &mut self.header[idx],
            SectionKind::Body => &mut self.body[idx],
            SectionKind::Footer => &mut self.footer[idx],
        }
    }
}

fn get_section(table: &TableNode, kind: SectionKind, idx: usize) -> &TableSection {
    match kind {
        SectionKind::Header => &table.header_sections[idx],
        SectionKind::Body => &table.body_sections[idx],
        SectionKind::Footer => &table.footer_sections[idx],
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_all_sections(
    table: &TableNode,
    geom: &TableHorizontalGeometry,
    is_collapse: bool,
    cache: &mut PreparedTableCache,
    font_cx: &mut ParleyFontContext,
    worker_sync: Option<&WorkerFontSync>,
    layout_cx: &mut LayoutContext<TextBrush>,
    mut collector: Option<&mut crate::ContainerSizeCollector>,
) -> AllLaidOutSections {
    let header = table
        .header_sections
        .iter()
        .enumerate()
        .map(|(i, s)| {
            layout_section_cells(
                s,
                SectionKind::Header,
                i,
                geom,
                is_collapse,
                cache,
                font_cx,
                worker_sync,
                layout_cx,
                collector.as_deref_mut(),
            )
        })
        .collect();
    let body = table
        .body_sections
        .iter()
        .enumerate()
        .map(|(i, s)| {
            layout_section_cells(
                s,
                SectionKind::Body,
                i,
                geom,
                is_collapse,
                cache,
                font_cx,
                worker_sync,
                layout_cx,
                collector.as_deref_mut(),
            )
        })
        .collect();
    let footer = table
        .footer_sections
        .iter()
        .enumerate()
        .map(|(i, s)| {
            layout_section_cells(
                s,
                SectionKind::Footer,
                i,
                geom,
                is_collapse,
                cache,
                font_cx,
                worker_sync,
                layout_cx,
                collector.as_deref_mut(),
            )
        })
        .collect();
    AllLaidOutSections {
        header,
        body,
        footer,
    }
}

fn append_section_slice_rows(
    sections: &[TableSection],
    kind: SectionKind,
    out: &mut Vec<SliceRowRef>,
) {
    for (sec_idx, sec) in sections.iter().enumerate() {
        let len = sec.rows.len();
        for r in 0..len {
            out.push(SliceRowRef {
                kind,
                section_idx: sec_idx,
                row_idx: r,
                is_section_first: r == 0,
                is_section_last: r + 1 == len,
            });
        }
    }
}

/// Returns `true` if a table cell has no visible content (per CSS 2.1 §17.6.1.1 `empty-cells: hide`).
fn cell_is_visually_empty(cell: &TableCell) -> bool {
    use crate::inline::InlineItem;

    fn child_has_visible_content(child: &BlockChild) -> bool {
        match child {
            BlockChild::Inline { items, .. } => items.iter().any(|it| match it {
                InlineItem::Text { text, style, .. } => {
                    style.visibility == pagedom_css::Visibility::Visible
                        && !text.chars().all(char::is_whitespace)
                }
                InlineItem::LineBreak { .. } => false,
                InlineItem::TargetCounter { style, .. }
                | InlineItem::Leader { style, .. }
                | InlineItem::ListMarker { style, .. } => {
                    style.visibility == pagedom_css::Visibility::Visible
                }
                InlineItem::FootnoteCall(_) => true,
            }),
            BlockChild::Block(b) => {
                b.is_hr
                    || (b.style.visibility == pagedom_css::Visibility::Visible
                        && has_visible_box(&b.style, &b.background_layers))
                    || b.children.iter().any(child_has_visible_content)
            }
            BlockChild::FlexGrid(fg) => {
                fg.style.visibility == pagedom_css::Visibility::Visible
                    && (!fg.children.is_empty()
                        || has_visible_box(&fg.style, &fg.background_layers))
            }
            BlockChild::Table(t) => t.style.visibility == pagedom_css::Visibility::Visible,
            BlockChild::Replaced(r) => r.style.visibility == pagedom_css::Visibility::Visible,
            BlockChild::RunningElement { .. } => false,
        }
    }
    !cell.content.children.iter().any(child_has_visible_content)
}

/// Emits fragments for one page slice of a table starting at `slice_top_y`.
///
/// Returns the total vertical height consumed by this slice.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn emit_table_slice(
    table: &TableNode,
    laid: &mut AllLaidOutSections,
    geom: &TableHorizontalGeometry,
    slice_rows: &[SliceRowRef],
    slice_top_y: f32,
    is_first_slice: bool,
    is_last_slice: bool,
    out_fragments: &mut Vec<Fragment>,
) -> f32 {
    if slice_rows.is_empty() {
        return 0.0;
    }

    let is_collapse = table.style.border_collapse == BorderCollapse::Collapse;
    let r_count = slice_rows.len();
    let c_count = table.num_cols;

    let collapsed_grid = if is_collapse {
        Some(resolve_collapsed_grid(
            table,
            slice_rows,
            is_first_slice || !table.header_sections.is_empty(),
            is_last_slice || !table.footer_sections.is_empty(),
        ))
    } else {
        None
    };

    // Compute per-row Y positions (`y_rows[r]`) and total slice height.
    let (y_rows, row_hs, total_slice_h) = if let Some(ref cg) = collapsed_grid {
        let top_half = cg.h_line_w[0] * 0.5;
        let bottom_half = cg.h_line_w[r_count] * 0.5;
        let mut ys = Vec::with_capacity(r_count + 1);
        let mut hs = Vec::with_capacity(r_count);
        let mut cur_y = slice_top_y + top_half;
        for rref in slice_rows {
            ys.push(cur_y);
            let h = laid.get(rref.kind, rref.section_idx).row_heights[rref.row_idx];
            hs.push(h);
            cur_y += h;
        }
        ys.push(cur_y);
        let total_h = (cur_y - slice_top_y) + bottom_half;
        (ys, hs, total_h)
    } else {
        let tbw = table.style.borders.widths();
        let top_chrome = if is_first_slice {
            tbw.top.raw() + table.style.padding.top.raw()
        } else {
            0.0
        };
        let bottom_chrome = if is_last_slice {
            tbw.bottom.raw() + table.style.padding.bottom.raw()
        } else {
            0.0
        };
        let mut ys = Vec::with_capacity(r_count);
        let mut hs = Vec::with_capacity(r_count);
        let mut cur_y = slice_top_y + top_chrome + geom.spacing_v;
        for rref in slice_rows {
            ys.push(cur_y);
            let h = laid.get(rref.kind, rref.section_idx).row_heights[rref.row_idx];
            hs.push(h);
            cur_y += h + geom.spacing_v;
        }
        let total_h = (cur_y - slice_top_y) + bottom_chrome;
        (ys, hs, total_h)
    };

    // Layer 1: Table background (and outer border in separate mode).
    if is_collapse {
        if table.style.background_color.a > 0 {
            let bg_x = geom.table_x.raw() + geom.outer_left_half;
            let bg_w =
                (geom.table_width.raw() - geom.outer_left_half - geom.outer_right_half).max(0.0);
            let bg_y = y_rows[0];
            let bg_h = (y_rows[r_count] - y_rows[0]).max(0.0);
            out_fragments.push(Fragment {
                rect: Rect {
                    x: Pt(bg_x),
                    y: Pt(bg_y),
                    width: Pt(bg_w),
                    height: Pt(bg_h),
                },
                kind: FragmentKind::Box {
                    background: table.style.background_color,
                    background_layers: table.background_layers.clone(),
                    borders: Borders::default(),
                    border_radius: CornerRadii::default(),
                    box_shadows: table.style.box_shadows().to_vec(),
                },
                tag: FragmentTag::Artifact(ArtifactKind::Layout),
            });
        }
    } else if table.style.visibility == pagedom_css::Visibility::Visible
        && has_visible_box(&table.style, &table.background_layers)
    {
        let borders = Borders {
            top: if is_first_slice {
                table.style.borders.top
            } else {
                BorderSide::default()
            },
            right: table.style.borders.right,
            bottom: if is_last_slice {
                table.style.borders.bottom
            } else {
                BorderSide::default()
            },
            left: table.style.borders.left,
        };
        out_fragments.push(Fragment {
            rect: Rect {
                x: geom.table_x,
                y: Pt(slice_top_y),
                width: geom.table_width,
                height: Pt(total_slice_h),
            },
            kind: FragmentKind::Box {
                background: table.style.background_color,
                background_layers: table.background_layers.clone(),
                borders,
                border_radius: table.style.border_radius,
                box_shadows: table.style.box_shadows().to_vec(),
            },
            tag: FragmentTag::Artifact(ArtifactKind::Layout),
        });
    }

    // Layer 2: Column (`<col>`) backgrounds.
    let grid_top = y_rows[0];
    let grid_bottom = if is_collapse {
        y_rows[r_count]
    } else {
        y_rows[r_count - 1] + row_hs[r_count - 1]
    };
    let (grid_left, grid_right) = if geom.is_rtl {
        (
            geom.col_xs[c_count - 1],
            geom.col_xs[0] + geom.col_widths[0],
        )
    } else {
        (
            geom.col_xs[0],
            geom.col_xs[c_count - 1] + geom.col_widths[c_count - 1],
        )
    };
    let grid_span_w = (grid_right - grid_left).max(0.0);

    for (c, col_def) in table.cols.iter().enumerate().take(c_count) {
        if col_def.background_color.a > 0 {
            out_fragments.push(Fragment {
                rect: Rect {
                    x: Pt(geom.col_xs[c]),
                    y: Pt(grid_top),
                    width: Pt(geom.col_widths[c]),
                    height: Pt((grid_bottom - grid_top).max(0.0)),
                },
                kind: FragmentKind::Box {
                    background: col_def.background_color,
                    background_layers: Vec::new(),
                    borders: Borders::default(),
                    border_radius: CornerRadii::default(),
                    box_shadows: Vec::new(),
                },
                tag: FragmentTag::Artifact(ArtifactKind::Layout),
            });
        }
    }

    // Layer 3: Row-group (`<thead>`/`<tbody>`/`<tfoot>`) and Row (`<tr>`) backgrounds.
    for (sr, rref) in slice_rows.iter().enumerate() {
        let sec = get_section(table, rref.kind, rref.section_idx);
        let ry = y_rows[sr];
        let rh = row_hs[sr];
        if sec.style.background_color.a > 0 {
            out_fragments.push(Fragment {
                rect: Rect {
                    x: Pt(grid_left),
                    y: Pt(ry),
                    width: Pt(grid_span_w),
                    height: Pt(rh),
                },
                kind: FragmentKind::Box {
                    background: sec.style.background_color,
                    background_layers: Vec::new(),
                    borders: Borders::default(),
                    border_radius: CornerRadii::default(),
                    box_shadows: Vec::new(),
                },
                tag: FragmentTag::Artifact(ArtifactKind::Layout),
            });
        }
        let row_bg = sec.rows[rref.row_idx].style.background_color;
        if row_bg.a > 0 {
            out_fragments.push(Fragment {
                rect: Rect {
                    x: Pt(grid_left),
                    y: Pt(ry),
                    width: Pt(grid_span_w),
                    height: Pt(rh),
                },
                kind: FragmentKind::Box {
                    background: row_bg,
                    background_layers: Vec::new(),
                    borders: Borders::default(),
                    border_radius: CornerRadii::default(),
                    box_shadows: Vec::new(),
                },
                tag: FragmentTag::Artifact(ArtifactKind::Layout),
            });
        }
    }

    // Layer 4: Cell backgrounds (+ cell borders in separate mode) and cell content.
    // Because rows from any `(kind, section_idx)` appear contiguously in `slice_rows`, a
    // `rowspan > 1` cell has already been emitted iff the immediately preceding slice row
    // in the same section occupies column `c` with the same `cell_idx` (O(1), zero allocs).
    for (sr, rref) in slice_rows.iter().enumerate() {
        let sec = get_section(table, rref.kind, rref.section_idx);
        let laid_sec = laid.get_mut(rref.kind, rref.section_idx);
        let can_move_fragments = rref.kind == SectionKind::Body || is_last_slice;

        for c in 0..c_count {
            let Some(cell_idx) = sec.grid[rref.row_idx][c] else {
                continue;
            };
            let cell = &sec.cells[cell_idx];
            if cell.col != c {
                continue;
            }
            if sr > 0 {
                let prev_ref = slice_rows[sr - 1];
                if prev_ref.kind == rref.kind
                    && prev_ref.section_idx == rref.section_idx
                    && sec.grid[prev_ref.row_idx][c] == Some(cell_idx)
                {
                    continue;
                }
            }

            // Count how many consecutive slice rows this cell occupies starting at `sr`.
            let mut visible_span = 1_usize;
            while sr + visible_span < r_count {
                let next_ref = slice_rows[sr + visible_span];
                if next_ref.kind == rref.kind
                    && next_ref.section_idx == rref.section_idx
                    && sec.grid[next_ref.row_idx][c] == Some(cell_idx)
                {
                    visible_span += 1;
                } else {
                    break;
                }
            }

            let (cell_x, cell_w) = geom.cell_span_bounds(cell.col, cell.colspan);
            let cell_y = y_rows[sr];
            let last_sr = sr + visible_span - 1;
            let cell_h = (y_rows[last_sr] + row_hs[last_sr] - cell_y).max(0.0);

            if is_collapse {
                if cell.style.visibility == pagedom_css::Visibility::Visible
                    && (cell.style.background_color.a > 0
                        || !cell.content.background_layers.is_empty()
                        || !cell.style.box_shadows().is_empty())
                {
                    out_fragments.push(Fragment {
                        rect: Rect {
                            x: Pt(cell_x),
                            y: Pt(cell_y),
                            width: Pt(cell_w),
                            height: Pt(cell_h),
                        },
                        kind: FragmentKind::Box {
                            background: cell.style.background_color,
                            background_layers: cell.content.background_layers.clone(),
                            borders: Borders::default(),
                            border_radius: CornerRadii::default(),
                            box_shadows: cell.style.box_shadows().to_vec(),
                        },
                        tag: FragmentTag::Artifact(ArtifactKind::Layout),
                    });
                }
            } else if cell.style.visibility == pagedom_css::Visibility::Visible
                && has_visible_box(&cell.style, &cell.content.background_layers)
                && !(cell.style.empty_cells == pagedom_css::EmptyCells::Hide
                    && cell_is_visually_empty(cell))
            {
                out_fragments.push(Fragment {
                    rect: Rect {
                        x: Pt(cell_x),
                        y: Pt(cell_y),
                        width: Pt(cell_w),
                        height: Pt(cell_h),
                    },
                    kind: FragmentKind::Box {
                        background: cell.style.background_color,
                        background_layers: cell.content.background_layers.clone(),
                        borders: cell.style.borders,
                        border_radius: cell.style.border_radius,
                        box_shadows: cell.style.box_shadows().to_vec(),
                    },
                    tag: FragmentTag::Artifact(ArtifactKind::Layout),
                });
            }

            // Position cell inner content with vertical alignment.
            let bw = cell.style.borders.widths();
            let (inset_left, inset_top, inset_bottom) = if is_collapse {
                (
                    bw.left.raw() * 0.5 + cell.style.padding.left.raw(),
                    bw.top.raw() * 0.5 + cell.style.padding.top.raw(),
                    bw.bottom.raw() * 0.5 + cell.style.padding.bottom.raw(),
                )
            } else {
                (
                    bw.left.raw() + cell.style.padding.left.raw(),
                    bw.top.raw() + cell.style.padding.top.raw(),
                    bw.bottom.raw() + cell.style.padding.bottom.raw(),
                )
            };

            let laid_cell = &mut laid_sec.cells[cell_idx];
            let avail_inner_h = (cell_h - inset_top - inset_bottom).max(0.0);
            let extra_y = (avail_inner_h - laid_cell.content_height).max(0.0);
            let v_offset = match cell.style.vertical_align {
                VerticalAlign::Top
                | VerticalAlign::Baseline
                | VerticalAlign::Super
                | VerticalAlign::Sub => 0.0,
                VerticalAlign::Middle => extra_y * 0.5,
                VerticalAlign::Bottom => extra_y,
            };

            let repeated_artifact = match rref.kind {
                SectionKind::Header if !is_first_slice => Some(ArtifactKind::Header),
                SectionKind::Footer if !is_last_slice => Some(ArtifactKind::Footer),
                _ => None,
            };

            let content_x = cell_x + inset_left;
            let content_y = cell_y + inset_top + v_offset;
            if can_move_fragments {
                let mut moved = std::mem::take(&mut laid_cell.fragments);
                translate_fragments(&mut moved, content_x, content_y);
                if let Some(art_kind) = repeated_artifact {
                    mark_fragments_as_artifact(&mut moved, art_kind);
                }
                out_fragments.extend(moved);
            } else {
                let mut cloned = laid_cell.fragments.clone();
                translate_fragments(&mut cloned, content_x, content_y);
                if let Some(art_kind) = repeated_artifact {
                    mark_fragments_as_artifact(&mut cloned, art_kind);
                }
                out_fragments.extend(cloned);
            }
        }
    }

    // Layer 5: Collapsed borders painted on top of all backgrounds with coalesced runs & clean corners.
    if let Some(ref cg) = collapsed_grid {
        emit_collapsed_borders(cg, geom, &y_rows, r_count, c_count, out_fragments);
    }

    total_slice_h
}

/// Emits coalesced collapsed horizontal and vertical border segments with clean corner joins.
#[allow(clippy::too_many_lines)]
fn emit_collapsed_borders(
    cg: &CollapsedGrid,
    geom: &TableHorizontalGeometry,
    y_rows: &[f32],
    r_count: usize,
    c_count: usize,
    out_fragments: &mut Vec<Fragment>,
) {
    // Build `x_grid` of length `c_count + 1`.
    let mut x_grid = Vec::with_capacity(c_count + 1);
    if geom.is_rtl {
        for c in 0..c_count {
            x_grid.push(geom.col_xs[c] + geom.col_widths[c]);
        }
        x_grid.push(geom.col_xs[c_count - 1]);
    } else {
        x_grid.extend(geom.col_xs.iter().copied().take(c_count));
        x_grid.push(geom.col_xs[c_count - 1] + geom.col_widths[c_count - 1]);
    }

    // Helper: max adjacent vertical border half-width meeting grid point `(r, c)`.
    let v_half_at = |r: usize, c: usize| -> f32 {
        let mut w = 0.0_f32;
        if r > 0 {
            w = w.max(cg.v_edges[r - 1][c].effective_width().raw());
        }
        if r < r_count {
            w = w.max(cg.v_edges[r][c].effective_width().raw());
        }
        w * 0.5
    };

    // 1. Horizontal segments on grid lines `0..=r_count`, coalescing contiguous identical borders.
    for r in 0..=r_count {
        let cy = y_rows[r];
        let mut c = 0_usize;
        while c < c_count {
            let side = cg.h_edges[r][c];
            let bw = side.effective_width().raw();
            if bw <= 0.0 || side.color.a == 0 {
                c += 1;
                continue;
            }
            let start_c = c;
            while c + 1 < c_count && cg.h_edges[r][c + 1] == side {
                c += 1;
            }
            let end_c = c + 1;

            let (x0, x1) = if geom.is_rtl {
                (
                    x_grid[end_c] - v_half_at(r, end_c),
                    x_grid[start_c] + v_half_at(r, start_c),
                )
            } else {
                (
                    x_grid[start_c] - v_half_at(r, start_c),
                    x_grid[end_c] + v_half_at(r, end_c),
                )
            };

            out_fragments.push(Fragment {
                rect: Rect {
                    x: Pt(x0),
                    y: Pt(cy - bw * 0.5),
                    width: Pt((x1 - x0).max(0.0)),
                    height: Pt(bw),
                },
                kind: FragmentKind::Box {
                    background: Color::TRANSPARENT,
                    background_layers: Vec::new(),
                    borders: Borders {
                        top: side,
                        ..Borders::default()
                    },
                    border_radius: CornerRadii::default(),
                    box_shadows: Vec::new(),
                },
                tag: FragmentTag::Artifact(ArtifactKind::Layout),
            });
            c = end_c;
        }
    }

    // 2. Vertical segments on grid lines `0..=c_count`, coalescing contiguous identical borders.
    for c in 0..=c_count {
        let cx = x_grid[c];
        let mut r = 0_usize;
        while r < r_count {
            let side = cg.v_edges[r][c];
            let bw = side.effective_width().raw();
            if bw <= 0.0 || side.color.a == 0 {
                r += 1;
                continue;
            }
            let start_r = r;
            while r + 1 < r_count && cg.v_edges[r + 1][c] == side {
                r += 1;
            }
            let end_r = r + 1;

            let y0 = y_rows[start_r];
            let y1 = y_rows[end_r];
            out_fragments.push(Fragment {
                rect: Rect {
                    x: Pt(cx - bw * 0.5),
                    y: Pt(y0),
                    width: Pt(bw),
                    height: Pt((y1 - y0).max(0.0)),
                },
                kind: FragmentKind::Box {
                    background: Color::TRANSPARENT,
                    background_layers: Vec::new(),
                    borders: Borders {
                        left: side,
                        ..Borders::default()
                    },
                    border_radius: CornerRadii::default(),
                    box_shadows: Vec::new(),
                },
                tag: FragmentTag::Artifact(ArtifactKind::Layout),
            });
            r = end_r;
        }
    }
}

// ============================================================================
// Fragmentation-First Table Pagination (Repeating `<thead>` / `<tfoot>`)
// ============================================================================

/// A single atomic unit of body rows (never broken internally unless taller than a full page).
struct BodyCluster {
    section_idx: usize,
    row_start: usize,
    row_end: usize,
    height: f32,
    break_before: BreakRule,
    break_after: BreakRule,
}

/// Lays out and paginates a [`TableNode`] directly into the active [`Paginator`].
pub(crate) fn layout_table_paginated(
    paginator: &mut Paginator<'_>,
    table: &TableNode,
    container_x: Pt,
    container_width: Pt,
) -> Result<(), LayoutError> {
    layout_table_paginated_with_override(paginator, table, container_x, container_width, None)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn layout_table_paginated_with_override(
    paginator: &mut Paginator<'_>,
    table: &TableNode,
    mut container_x: Pt,
    mut container_width: Pt,
    override_box: Option<BoxOverride>,
) -> Result<(), LayoutError> {
    let zero_v = override_box.is_some_and(|o| o.zero_vertical_margins);
    let eff_margin_top = if zero_v {
        Pt::ZERO
    } else {
        table.style.margin.top
    };
    let eff_margin_bottom = if zero_v {
        Pt::ZERO
    } else {
        table.style.margin.bottom
    };
    let initial_ox = paginator.current_page().style.margin.left;
    let initial_cw = paginator.current_page().style.content_width();
    let matches_page_box = (container_x.raw() - initial_ox.raw()).abs() < 0.05
        && (container_width.raw() - initial_cw.raw()).abs() < 0.05;

    let switched = paginator.switch_page_name(table.style.page())?;
    paginator.apply_forced_break(table.style.break_before)?;
    if (switched || table.style.break_before.is_forced()) && matches_page_box {
        container_x = paginator.current_page().style.margin.left;
        container_width = paginator.current_page().style.content_width();
    }

    paginator.record_element_counter_reset(&table.style);

    if table.num_cols == 0 {
        if let Some(id) = &table.id {
            let (_, origin_y) = paginator.content_origin();
            paginator.record_anchor(
                id,
                container_x,
                Pt(origin_y.raw() + paginator.cursor_y.raw()),
            );
        }
        // Still render captions if present on an empty table.
        for cap in table
            .top_captions
            .iter()
            .chain(table.bottom_captions.iter())
        {
            paginator.layout_block(cap, container_x, container_width, false)?;
        }
        return Ok(());
    }

    let is_collapse = table.style.border_collapse == BorderCollapse::Collapse;
    let mut cache = PreparedTableCache::new_empty(table);
    let worker_sync = paginator.worker_sync.clone();
    let t_sizing = Stopwatch::start_if(paginator.profile);
    let mut geom = resolve_table_horizontal_geometry(
        table,
        container_x,
        container_width,
        override_box,
        &mut cache,
        paginator.font_cx,
        Some(&worker_sync),
        &mut paginator.layout_cx,
    );
    paginator.timings.table_sizing_us += t_sizing.elapsed_us();

    let t_cells = Stopwatch::start_if(paginator.profile);
    let mut laid = layout_all_sections(
        table,
        &geom,
        is_collapse,
        &mut cache,
        paginator.font_cx,
        Some(&worker_sync),
        &mut paginator.layout_cx,
        paginator.container_collector.as_mut(),
    );
    drop(cache);
    paginator.timings.table_cell_layout_us += t_cells.elapsed_us();
    let t_emit = Stopwatch::start_if(paginator.profile);

    // Collect repeating header & footer rows.
    let mut header_rows = Vec::new();
    append_section_slice_rows(
        &table.header_sections,
        SectionKind::Header,
        &mut header_rows,
    );
    let mut footer_rows = Vec::new();
    append_section_slice_rows(
        &table.footer_sections,
        SectionKind::Footer,
        &mut footer_rows,
    );

    let header_h = section_group_height(&laid.header, geom.spacing_v);
    let footer_h = section_group_height(&laid.footer, geom.spacing_v);

    // Build flattened body clusters across all `<tbody>` sections.
    let mut body_clusters: Vec<BodyCluster> = Vec::new();
    for (sec_idx, sec) in table.body_sections.iter().enumerate() {
        let laid_sec = &laid.body[sec_idx];
        for &(row_start, row_end) in &laid_sec.clusters {
            let row_sum: f32 = laid_sec.row_heights[row_start..row_end].iter().sum();
            let internal_gaps = geom.spacing_v * (row_end.saturating_sub(row_start + 1) as f32);
            let break_before = sec.rows[row_start].style.break_before;
            let break_after = sec.rows[row_end - 1].style.break_after;
            body_clusters.push(BodyCluster {
                section_idx: sec_idx,
                row_start,
                row_end,
                height: row_sum + internal_gaps,
                break_before,
                break_after,
            });
        }
    }

    let mut page_h = paginator.current_page().style.content_height().raw();
    let table_top_chrome = if is_collapse {
        table.style.borders.top.effective_width().raw() * 0.5
    } else {
        table.style.borders.top.effective_width().raw()
            + table.style.padding.top.raw()
            + geom.spacing_v
    };
    let table_bottom_chrome = if is_collapse {
        table.style.borders.bottom.effective_width().raw() * 0.5
    } else {
        table.style.borders.bottom.effective_width().raw()
            + table.style.padding.bottom.raw()
            + geom.spacing_v
    };

    // Only repeat `<thead>`/`<tfoot>` across page breaks if they leave real space for body rows.
    let repeat_header = !header_rows.is_empty() && (header_h + footer_h < page_h * 0.75);
    let repeat_footer = !footer_rows.is_empty() && (header_h + footer_h < page_h * 0.75);

    let sync_page_geom = |paginator: &Paginator<'_>,
                          container_x: &mut Pt,
                          container_width: &mut Pt,
                          page_h: &mut f32,
                          geom: &mut TableHorizontalGeometry| {
        *page_h = paginator.current_page().style.content_height().raw();
        if matches_page_box {
            let new_x = paginator.current_page().style.margin.left;
            let new_w = paginator.current_page().style.content_width();
            let dx = new_x.raw() - container_x.raw();
            if dx.abs() > 0.01 {
                geom.table_x = Pt(geom.table_x.raw() + dx);
                for cx in &mut geom.col_xs {
                    *cx += dx;
                }
            }
            *container_x = new_x;
            *container_width = new_w;
        }
    };

    // Check `break-inside: avoid` or minimum starting height (never orphan `<thead>` alone).
    if paginator.page_has_content {
        let margin_gap = paginator.peek_collapsed_margin(eff_margin_top);
        let remaining = paginator.remaining_height();
        let full_body_h = section_group_height(&laid.body, geom.spacing_v);
        let full_h = table_top_chrome + header_h + full_body_h + footer_h + table_bottom_chrome;
        let first_cluster_h = body_clusters.first().map_or(0.0, |c| c.height);
        let min_start_h = table_top_chrome
            + header_h
            + first_cluster_h
            + if repeat_footer { footer_h } else { 0.0 }
            + table_bottom_chrome;

        let should_defer = if table.style.break_inside == BreakRule::Avoid {
            margin_gap + full_h > remaining && full_h <= page_h
        } else {
            margin_gap + min_start_h > remaining && min_start_h <= page_h
        };
        if should_defer {
            paginator.new_page()?;
            sync_page_geom(
                paginator,
                &mut container_x,
                &mut container_width,
                &mut page_h,
                &mut geom,
            );
        }
    }

    paginator.apply_collapsed_margin(eff_margin_top);

    if let Some(id) = &table.id {
        let (_, origin_y) = paginator.content_origin();
        paginator.record_anchor(
            id,
            geom.table_x,
            Pt(origin_y.raw() + paginator.cursor_y.raw()),
        );
    }

    // Emit top captions once before the table grid.
    for cap in &table.top_captions {
        paginator.layout_block(cap, geom.table_x, geom.table_width, false)?;
    }

    // Special case: table has only `<thead>` and/or `<tfoot>` with zero body rows.
    if body_clusters.is_empty() {
        let mut slice_rows = Vec::with_capacity(header_rows.len() + footer_rows.len());
        slice_rows.extend_from_slice(&header_rows);
        slice_rows.extend_from_slice(&footer_rows);
        if !slice_rows.is_empty() {
            let (_, origin_y) = paginator.content_origin();
            let slice_top_y = origin_y.raw() + paginator.cursor_y.raw();
            let h = emit_table_slice(
                table,
                &mut laid,
                &geom,
                &slice_rows,
                slice_top_y,
                true,
                true,
                &mut paginator.current_page_mut().fragments,
            );
            paginator.cursor_y = Pt(paginator.cursor_y.raw() + h);
            paginator.page_has_content = true;
        }
    } else {
        // Paginate body clusters across pages, repeating `<thead>` and `<tfoot>` on every slice.
        let mut cluster_idx = 0_usize;
        let mut is_first_slice = true;

        while cluster_idx < body_clusters.len() {
            let include_header = !header_rows.is_empty() && (is_first_slice || repeat_header);
            let slice_header_h = if include_header {
                header_h + if is_collapse { 0.0 } else { geom.spacing_v }
            } else {
                0.0
            };

            let top_c = if is_first_slice || is_collapse {
                table_top_chrome
            } else {
                geom.spacing_v
            };

            let remaining = paginator.remaining_height();
            let reserved_footer = if repeat_footer {
                footer_h + if is_collapse { 0.0 } else { geom.spacing_v }
            } else {
                0.0
            };
            let budget_for_body =
                (remaining - top_c - slice_header_h - reserved_footer - table_bottom_chrome)
                    .max(0.0);

            let mut taken_end = cluster_idx;
            let mut used_body_h = 0.0_f32;
            let mut forced_break_after = BreakRule::Auto;

            while taken_end < body_clusters.len() {
                let cluster = &body_clusters[taken_end];
                if taken_end > cluster_idx && cluster.break_before.is_forced() {
                    break;
                }
                let gap = if taken_end > cluster_idx {
                    geom.spacing_v
                } else {
                    0.0
                };
                // If this is the very last cluster and footer wasn't repeated, also check if
                // non-repeating footer fits on this page.
                let extra_final_footer = if !repeat_footer && taken_end + 1 == body_clusters.len() {
                    footer_h
                } else {
                    0.0
                };

                if used_body_h + gap + cluster.height + extra_final_footer <= budget_for_body + 0.05
                {
                    used_body_h += gap + cluster.height;
                    taken_end += 1;
                    if cluster.break_after.is_forced() {
                        forced_break_after = cluster.break_after;
                        break;
                    }
                } else {
                    break;
                }
            }

            if taken_end == cluster_idx {
                if paginator.page_has_content {
                    paginator.new_page()?;
                    sync_page_geom(
                        paginator,
                        &mut container_x,
                        &mut container_width,
                        &mut page_h,
                        &mut geom,
                    );
                    continue;
                }
                // Empty page and single cluster exceeds page height: force progress by taking
                // this cluster (or splitting a giant rowspan cluster at row boundaries if needed).
                taken_end = cluster_idx + 1;
            }

            let is_last_slice = taken_end == body_clusters.len();
            let include_footer = !footer_rows.is_empty() && (is_last_slice || repeat_footer);

            let mut slice_rows = Vec::new();
            if include_header {
                slice_rows.extend_from_slice(&header_rows);
            }
            for cluster in &body_clusters[cluster_idx..taken_end] {
                let sec_len = table.body_sections[cluster.section_idx].rows.len();
                for r in cluster.row_start..cluster.row_end {
                    slice_rows.push(SliceRowRef {
                        kind: SectionKind::Body,
                        section_idx: cluster.section_idx,
                        row_idx: r,
                        is_section_first: r == 0,
                        is_section_last: r + 1 == sec_len,
                    });
                }
            }
            if include_footer {
                slice_rows.extend_from_slice(&footer_rows);
            }

            let (_, origin_y) = paginator.content_origin();
            let slice_top_y = origin_y.raw() + paginator.cursor_y.raw();
            let slice_h = emit_table_slice(
                table,
                &mut laid,
                &geom,
                &slice_rows,
                slice_top_y,
                is_first_slice,
                is_last_slice,
                &mut paginator.current_page_mut().fragments,
            );
            paginator.cursor_y = Pt(paginator.cursor_y.raw() + slice_h);
            paginator.page_has_content = true;

            cluster_idx = taken_end;
            is_first_slice = false;

            if forced_break_after.is_forced() {
                paginator.apply_forced_break(forced_break_after)?;
                sync_page_geom(
                    paginator,
                    &mut container_x,
                    &mut container_width,
                    &mut page_h,
                    &mut geom,
                );
            } else if cluster_idx < body_clusters.len() {
                let next_break = body_clusters[cluster_idx].break_before;
                if next_break.is_forced() {
                    paginator.apply_forced_break(next_break)?;
                } else {
                    paginator.new_page()?;
                }
                sync_page_geom(
                    paginator,
                    &mut container_x,
                    &mut container_width,
                    &mut page_h,
                    &mut geom,
                );
            }
        }
    }

    // Emit bottom captions once after the table grid.
    for cap in &table.bottom_captions {
        paginator.layout_block(cap, geom.table_x, geom.table_width, false)?;
    }

    paginator.pending_margin_bottom =
        collapse_margins(paginator.pending_margin_bottom, eff_margin_bottom);
    if table.style.break_after.is_forced() && paginator.page_has_content {
        paginator.apply_forced_break(table.style.break_after)?;
    }
    // Single-use body cell fragments were moved out via `std::mem::take` during slice emission,
    // so `laid.body` no longer holds heap fragment buffers to tear down.
    drop(laid);
    paginator.timings.table_emit_us += t_emit.elapsed_us();

    Ok(())
}

/// Measures the unsplit height of a [`TableNode`] (for enclosing `break-inside: avoid` / `break-after: avoid`).
pub(crate) fn measure_table_height(
    table: &TableNode,
    container_width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> f32 {
    if table.num_cols == 0 {
        return 0.0;
    }
    let is_collapse = table.style.border_collapse == BorderCollapse::Collapse;
    let mut cache = PreparedTableCache::new_empty(table);
    let geom = resolve_table_horizontal_geometry(
        table,
        Pt::ZERO,
        container_width,
        None,
        &mut cache,
        font_cx,
        None,
        layout_cx,
    );
    let laid = layout_all_sections(
        table,
        &geom,
        is_collapse,
        &mut cache,
        font_cx,
        None,
        layout_cx,
        None,
    );
    let mut total = section_group_height(&laid.header, geom.spacing_v)
        + section_group_height(&laid.body, geom.spacing_v)
        + section_group_height(&laid.footer, geom.spacing_v);
    if is_collapse {
        let bw = table.style.borders.widths();
        total += f32::midpoint(bw.top.raw(), bw.bottom.raw());
    } else {
        total += table.style.borders.widths().vertical().raw()
            + table.style.padding.vertical().raw()
            + geom.spacing_v * 2.0;
    }
    total
}

/// Measures the minimum height needed to start a [`TableNode`] (header + first body row).
///
/// Uses an `O(cols)` fast estimate so headings with `break-after: avoid` preceding huge
/// tables never trigger a redundant full-table pass.
pub(crate) fn measure_table_min_start_height(
    table: &TableNode,
    container_width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> f32 {
    if table.num_cols == 0 {
        return 0.0;
    }
    let approx_col_w = Pt((container_width.raw() / (table.num_cols as f32)).max(12.0));
    let measure_row = |sec: &TableSection,
                       row_idx: usize,
                       fc: &mut ParleyFontContext,
                       lc: &mut LayoutContext<TextBrush>|
     -> f32 {
        let mut max_h = 0.0_f32;
        for cell in &sec.cells {
            if cell.row == row_idx && cell.rowspan == 1 {
                let span_w = Pt(approx_col_w.raw() * (cell.colspan as f32));
                let bw = cell.style.borders.widths();
                let inner_w = Pt((span_w.raw()
                    - bw.horizontal().raw()
                    - cell.style.padding.horizontal().raw())
                .max(1.0));
                let (h, _) = layout_unpaginated_children(
                    &cell.content.children,
                    Pt::ZERO,
                    inner_w,
                    fc,
                    lc,
                    None,
                );
                max_h = max_h.max(h + bw.vertical().raw() + cell.style.padding.vertical().raw());
            }
        }
        max_h
    };

    let mut total = 0.0_f32;
    for sec in &table.header_sections {
        for r in 0..sec.rows.len() {
            total += measure_row(sec, r, font_cx, layout_cx);
        }
    }
    if let Some(first_body) = table.body_sections.first()
        && !first_body.rows.is_empty()
    {
        total += measure_row(first_body, 0, font_cx, layout_cx);
    }
    total
}

fn section_group_height(sections: &[LaidOutSection], spacing_v: f32) -> f32 {
    let mut total = 0.0_f32;
    for (i, sec) in sections.iter().enumerate() {
        if i > 0 && !sec.row_heights.is_empty() {
            total += spacing_v;
        }
        total += sec.total_height(spacing_v);
    }
    total
}

fn has_any_border(b: Borders) -> bool {
    [b.top, b.right, b.bottom, b.left]
        .iter()
        .any(|s| s.style != BorderStyle::None)
}
