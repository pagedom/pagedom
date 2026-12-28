//! CSS Flexbox & CSS Grid layout engine backed by `taffy` with fragmentation-first pagination.
//!
//! Translates Pagedom's [`ComputedStyle`] into `taffy::Style`, measures leaf items
//! (blocks, inline text via `parley`, nested tables, and replaced `<img>`/`<svg>`
//! elements) using `compute_layout_with_measure`, and paginates multi-row / multi-column
//! flex and grid containers cleanly across page breaks.

use crate::resources::AssetContext;
use std::collections::HashMap;
use std::sync::Arc;

use pagedom_css::{
    AlignContent as CssAlignContent, AlignItems as CssAlignItems, AlignSelf as CssAlignSelf,
    BoxSizing as CssBoxSizing, BreakRule, ComputedStyle, CornerRadii, Display as CssDisplay,
    FlexDirection as CssFlexDirection, FlexWrap as CssFlexWrap, GridAutoFlow as CssGridAutoFlow,
    GridLinePlacement as CssGridLinePlacement, GridRepeatCount as CssGridRepeatCount,
    GridTrackBreadth as CssGridTrackBreadth, GridTrackEntry as CssGridTrackEntry,
    GridTrackSize as CssGridTrackSize, JustifyContent as CssJustifyContent,
    JustifyItems as CssJustifyItems, JustifySelf as CssJustifySelf, Pt, SizeValue, StyleTree,
    Visibility,
};
use pagedom_dom::{Document, NodeData, NodeId};
use parley::{FontContext as ParleyFontContext, LayoutContext};
use taffy::prelude as tf;
use taffy::style_helpers::{TaffyAuto, TaffyGridLine, TaffyMaxContent, TaffyMinContent};
use taffy::{
    AvailableSpace, Dimension, GridPlacement, GridTemplateComponent, GridTemplateRepetition,
    LengthPercentage, LengthPercentageAuto, Line, MaxTrackSizingFunction, MinTrackSizingFunction,
    NodeId as TaffyNodeId, RepetitionCount, Size, Style as TaffyStyle, TaffyTree,
    TrackSizingFunction,
};

use crate::accessibility::DomTagMap;
use crate::block::{
    BlockChild, BlockNode, BoxOverride, CounterEnv, Paginator, build_block_element,
    build_pseudo_block, collapse_margins, has_active_layer, has_visible_box,
    layout_replaced_unpaginated, measure_replaced_intrinsic_widths, resolve_block_target_height,
    wrap_unpaginated_box,
};
use crate::inline::{ActiveDecorations, InlineItem, PreparedInline, TextBrush};
use crate::media::{
    ReplacedNode, build_img_node, build_svg_node, resolve_background_layers,
    resolve_replaced_content_size,
};
use crate::table::{
    TableNode, build_table_node, layout_table_paginated_with_override, layout_unpaginated_table,
    measure_table_intrinsic_widths, translate_fragments,
};
use crate::{Fragment, FragmentKind, FragmentTag, LayoutError, Rect, ResolvedBackgroundLayer};

/// A CSS Flexbox or CSS Grid container node ready for `taffy` layout & fragmentation.
#[derive(Debug, Clone)]
pub(crate) struct FlexGridNode {
    pub id: Option<String>,
    pub node_id: Option<NodeId>,
    pub style: Arc<ComputedStyle>,
    pub background_layers: Vec<ResolvedBackgroundLayer>,
    pub children: Vec<FlexGridItem>,
}

/// A direct child item inside a [`FlexGridNode`] (CSS blockified item).
#[derive(Debug, Clone)]
pub(crate) enum FlexGridItem {
    FlexGrid(Box<FlexGridNode>),
    Block(BlockNode),
    Table(TableNode),
    Replaced(ReplacedNode),
}

impl FlexGridItem {
    fn style(&self) -> &ComputedStyle {
        match self {
            Self::FlexGrid(fg) => &fg.style,
            Self::Block(b) => &b.style,
            Self::Table(t) => &t.style,
            Self::Replaced(r) => &r.style,
        }
    }
}

/// Returns `true` if `display` establishes a Flexbox or CSS Grid formatting context.
#[must_use]
pub(crate) const fn is_flex_or_grid(display: CssDisplay) -> bool {
    matches!(
        display,
        CssDisplay::Flex | CssDisplay::InlineFlex | CssDisplay::Grid | CssDisplay::InlineGrid
    )
}

/// Builds a [`FlexGridNode`] from a DOM element with `display: flex | inline-flex | grid | inline-grid`.
#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::items_after_statements
)]
pub(crate) fn build_flex_grid_node(
    doc: &Document,
    style_tree: &StyleTree,
    elem_id: NodeId,
    preserve_ws: bool,
    assets: AssetContext<'_>,
    active_href: Option<&str>,
    tag_map: &DomTagMap,
    counters: &mut CounterEnv,
) -> FlexGridNode {
    let style = style_tree.get_arc(elem_id);
    let background_layers = resolve_background_layers(&style, assets);
    let container_tag = tag_map.tag_for(elem_id);
    let el_data = doc.element(elem_id);
    let next_href = if el_data.is_some_and(|e| e.tag.eq_ignore_ascii_case("a")) {
        el_data.and_then(|e| e.attr("href")).or(active_href)
    } else {
        active_href
    };
    let mut children = Vec::new();
    let mut pending_text: Vec<InlineItem> = Vec::new();

    if let Some(before) = style_tree.before_style_arc(elem_id)
        && let Some(block) =
            build_pseudo_block(doc, elem_id, &before, container_tag, assets, counters)
    {
        children.push(FlexGridItem::Block(block));
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_flex_grid_children(
        doc: &Document,
        style_tree: &StyleTree,
        parent_id: NodeId,
        parent_style: &ComputedStyle,
        container_tag: FragmentTag,
        preserve_ws: bool,
        assets: AssetContext<'_>,
        next_href: Option<&str>,
        tag_map: &DomTagMap,
        counters: &mut CounterEnv,
        pending_text: &mut Vec<InlineItem>,
        children: &mut Vec<FlexGridItem>,
        contents_depth: usize,
    ) {
        for child_id in doc.children(parent_id) {
            match &doc.get(child_id).data {
                NodeData::Element(el) => {
                    let child_style = style_tree.get(child_id);
                    if child_style.display == CssDisplay::None {
                        continue;
                    }
                    let child_preserve = preserve_ws || el.tag.eq_ignore_ascii_case("pre");
                    let child_href = if el.tag.eq_ignore_ascii_case("a") {
                        el.attr("href").or(next_href)
                    } else {
                        next_href
                    };
                    if child_style.display == CssDisplay::Contents {
                        if contents_depth < 128 {
                            collect_flex_grid_children(
                                doc,
                                style_tree,
                                child_id,
                                child_style,
                                container_tag,
                                child_preserve,
                                assets,
                                child_href,
                                tag_map,
                                counters,
                                pending_text,
                                children,
                                contents_depth + 1,
                            );
                        }
                        continue;
                    }
                    flush_anonymous_text_item(pending_text, parent_style, container_tag, children);

                    if el.tag.eq_ignore_ascii_case("img") {
                        if let Some(replaced) =
                            build_img_node(doc, style_tree, child_id, assets, child_href, tag_map)
                        {
                            children.push(FlexGridItem::Replaced(replaced));
                        }
                    } else if el.tag.eq_ignore_ascii_case("svg") {
                        if let Some(replaced) =
                            build_svg_node(doc, style_tree, child_id, assets, child_href, tag_map)
                        {
                            children.push(FlexGridItem::Replaced(replaced));
                        }
                    } else if is_flex_or_grid(child_style.display) {
                        let nested = build_flex_grid_node(
                            doc,
                            style_tree,
                            child_id,
                            child_preserve,
                            assets,
                            child_href,
                            tag_map,
                            counters,
                        );
                        children.push(FlexGridItem::FlexGrid(Box::new(nested)));
                    } else if child_style.display == CssDisplay::Table {
                        let table = build_table_node(
                            doc,
                            style_tree,
                            child_id,
                            child_preserve,
                            assets,
                            child_href,
                            tag_map,
                            counters,
                        );
                        children.push(FlexGridItem::Table(table));
                    } else {
                        // Per CSS Flexbox §4 & Grid §4, direct children (including `<span>`) are blockified.
                        let block = build_block_element(
                            doc,
                            style_tree,
                            child_id,
                            child_preserve,
                            assets,
                            child_href,
                            tag_map,
                            counters,
                        );
                        children.push(FlexGridItem::Block(block));
                    }
                }
                NodeData::Text(raw) if preserve_ws || !raw.trim().is_empty() => {
                    let text_style = style_tree.get_arc(child_id);
                    let struct_node = match tag_map.tag_for(child_id) {
                        FragmentTag::Struct(sid) => Some(sid),
                        _ => None,
                    };
                    pending_text.push(InlineItem::Text {
                        text: raw.clone(),
                        style: text_style,
                        preserve_whitespace: preserve_ws
                            || parent_style.white_space.preserves_spaces(),
                        decorations: ActiveDecorations::default().merge_with(
                            parent_style.text_decoration,
                            parent_style.color,
                            1.0,
                        ),
                        inline_opacity: 1.0,
                        link_href: next_href.map(ToString::to_string),
                        struct_node,
                        link_struct_node: tag_map.link_node_for(child_id),
                    });
                }
                _ => {}
            }
        }
    }

    collect_flex_grid_children(
        doc,
        style_tree,
        elem_id,
        &style,
        container_tag,
        preserve_ws,
        assets,
        next_href,
        tag_map,
        counters,
        &mut pending_text,
        &mut children,
        0,
    );
    flush_anonymous_text_item(&mut pending_text, &style, container_tag, &mut children);

    if let Some(after) = style_tree.after_style_arc(elem_id)
        && let Some(block) =
            build_pseudo_block(doc, elem_id, &after, container_tag, assets, counters)
    {
        children.push(FlexGridItem::Block(block));
    }

    // Stable sort by CSS `order` property (default 0 preserves DOM order).
    children.sort_by_key(|item| item.style().order());

    FlexGridNode {
        id: el_data.and_then(|e| e.id()).map(ToString::to_string),
        node_id: Some(elem_id),
        style,
        background_layers,
        children,
    }
}

fn flush_anonymous_text_item(
    pending: &mut Vec<InlineItem>,
    container_style: &ComputedStyle,
    container_tag: FragmentTag,
    out: &mut Vec<FlexGridItem>,
) {
    if pending.is_empty() {
        return;
    }
    let has_content = pending.iter().any(|item| match item {
        InlineItem::LineBreak { .. }
        | InlineItem::TargetCounter { .. }
        | InlineItem::Leader { .. }
        | InlineItem::FootnoteCall(_)
        | InlineItem::ListMarker { .. } => true,
        InlineItem::Text {
            text,
            preserve_whitespace,
            ..
        } => *preserve_whitespace || !text.trim().is_empty(),
    });
    if has_content {
        let mut anon_style = ComputedStyle {
            color: container_style.color,
            font_family: container_style.font_family.clone(),
            font_size: container_style.font_size,
            font_weight: container_style.font_weight,
            font_style: container_style.font_style,
            line_height: container_style.line_height,
            letter_spacing: container_style.letter_spacing,
            text_align: container_style.text_align,
            text_transform: container_style.text_transform,
            orphans: container_style.orphans,
            widows: container_style.widows,
            ..ComputedStyle::default()
        };
        anon_style.display = CssDisplay::Block;
        let anon_style = Arc::new(anon_style);
        out.push(FlexGridItem::Block(BlockNode {
            id: None,
            node_id: None,
            tag: container_tag,
            style: Arc::clone(&anon_style),
            background_layers: Vec::new(),
            list_marker: None,
            is_hr: false,
            string_sets: Vec::new(),
            bookmark: None,
            children: vec![BlockChild::Inline {
                items: std::mem::take(pending),
                style: anon_style,
                tag: container_tag,
                anchors: Vec::new(),
                string_sets: Vec::new(),
            }],
        }));
    } else {
        pending.clear();
    }
}

/// Context attached to each leaf or container node inside a temporary `TaffyTree`.
enum TaffyItemCtx<'a> {
    Container(&'a FlexGridNode),
    Block(&'a BlockNode),
    Table(&'a TableNode),
    Replaced(&'a ReplacedNode),
}

struct ComputedTaffy<'a> {
    tree: TaffyTree<TaffyItemCtx<'a>>,
    root: TaffyNodeId,
    direct_children: Vec<TaffyNodeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AvailKey {
    Definite(u32),
    MinContent,
    MaxContent,
}

impl AvailKey {
    fn from_space(space: AvailableSpace) -> Self {
        match space {
            AvailableSpace::Definite(v) => Self::Definite(f32_bits(v)),
            AvailableSpace::MinContent => Self::MinContent,
            AvailableSpace::MaxContent => Self::MaxContent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct MeasureKey {
    kind: u8,
    node_ptr: usize,
    known_w: Option<u32>,
    known_h: Option<u32>,
    avail_w: AvailKey,
    avail_h: AvailKey,
}

#[inline]
fn f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0_f32.to_bits()
    } else if v.is_nan() {
        f32::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

type CachedTableLayout = (
    f32,
    Option<Vec<Fragment>>,
    Option<crate::ContainerSizeCollector>,
);

/// Pure memoization cache scoped to a single immutable borrowed layout call.
///
/// Keys are immutable node addresses and normalized IEEE-754 bit patterns.
/// Maps are only queried by exact key and never iterated, preserving 100%
/// deterministic output across platforms (`x86_64` and `wasm32`).
#[derive(Default)]
struct TaffySession {
    measure_cache: HashMap<MeasureKey, Size<f32>>,
    prepared_inlines: HashMap<usize, PreparedInline>,
    inline_intrinsic_widths: HashMap<usize, (f32, f32)>,
    inline_height_cache: HashMap<(usize, u32), Option<f32>>,
    block_content_intrinsic_widths: HashMap<usize, (f32, f32)>,
    block_intrinsic_widths: HashMap<usize, (f32, f32)>,
    fg_intrinsic_widths: HashMap<usize, (f32, f32)>,
    table_intrinsic_widths: HashMap<usize, (f32, f32)>,
    block_children_height_cache: HashMap<(usize, u32), f32>,
    table_layout_cache: HashMap<(usize, u32), CachedTableLayout>,
    fg_height_cache: HashMap<(usize, u32), f32>,
    container_collector: Option<crate::ContainerSizeCollector>,
}

impl TaffySession {
    fn new() -> Self {
        Self::default()
    }

    fn new_with_recording(record_containers: bool) -> Self {
        Self {
            container_collector: record_containers.then(crate::ContainerSizeCollector::new),
            ..Self::default()
        }
    }

    fn take_or_prepare_inline(
        &mut self,
        child_ptr: usize,
        items: &[InlineItem],
        style: &ComputedStyle,
        font_cx: &mut ParleyFontContext,
        layout_cx: &mut LayoutContext<TextBrush>,
    ) -> PreparedInline {
        if let Some(prepared) = self.prepared_inlines.remove(&child_ptr) {
            return prepared;
        }
        PreparedInline::prepare(items, style, font_cx, layout_cx)
    }

    fn inline_widths(
        &mut self,
        child_ptr: usize,
        items: &[InlineItem],
        style: &ComputedStyle,
        font_cx: &mut ParleyFontContext,
        layout_cx: &mut LayoutContext<TextBrush>,
    ) -> (f32, f32) {
        if let Some(&cached) = self.inline_intrinsic_widths.get(&child_ptr) {
            return cached;
        }
        let prepared = self.take_or_prepare_inline(child_ptr, items, style, font_cx, layout_cx);
        let widths = prepared.content_widths();
        self.prepared_inlines.insert(child_ptr, prepared);
        self.inline_intrinsic_widths.insert(child_ptr, widths);
        widths
    }

    fn inline_height(
        &mut self,
        child_ptr: usize,
        items: &[InlineItem],
        style: &ComputedStyle,
        width: Pt,
        font_cx: &mut ParleyFontContext,
        layout_cx: &mut LayoutContext<TextBrush>,
    ) -> Option<f32> {
        let wrap_w = width.raw().max(1.0);
        let key = (child_ptr, f32_bits(wrap_w));
        if let Some(&cached) = self.inline_height_cache.get(&key) {
            return cached;
        }
        let mut prepared = self.take_or_prepare_inline(child_ptr, items, style, font_cx, layout_cx);
        self.inline_intrinsic_widths
            .entry(child_ptr)
            .or_insert_with(|| prepared.content_widths());
        let lines = prepared.break_lines(width);
        let result = if lines.is_empty() {
            None
        } else {
            Some(lines.iter().map(|l| l.height.raw()).sum::<f32>())
        };
        self.prepared_inlines.insert(child_ptr, prepared);
        self.inline_height_cache.insert(key, result);
        result
    }
}

/// Builds a `TaffyTree` for `node` and computes layout at `border_box_width` (with unconstrained height).
fn compute_taffy_tree<'a>(
    node: &'a FlexGridNode,
    border_box_width: Pt,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> Option<ComputedTaffy<'a>> {
    compute_taffy_tree_with_height(node, border_box_width, None, session, font_cx, layout_cx)
}

fn compute_taffy_tree_with_height<'a>(
    node: &'a FlexGridNode,
    border_box_width: Pt,
    root_height_override: Option<Pt>,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> Option<ComputedTaffy<'a>> {
    let mut tree: TaffyTree<TaffyItemCtx<'a>> = TaffyTree::new();
    tree.disable_rounding();

    let (root, direct_children) = build_taffy_subtree(
        &mut tree,
        node,
        true,
        border_box_width,
        root_height_override,
    )?;

    let avail = Size {
        width: AvailableSpace::Definite(border_box_width.raw().max(1.0)),
        height: AvailableSpace::MaxContent,
    };

    let _ = tree.compute_layout_with_measure(
        root,
        avail,
        |known_dimensions, available_space, _node_id, node_context, _style| {
            let Some(ctx) = node_context else {
                return Size::ZERO;
            };
            measure_taffy_leaf(
                ctx,
                known_dimensions,
                available_space,
                session,
                font_cx,
                layout_cx,
            )
        },
    );

    Some(ComputedTaffy {
        tree,
        root,
        direct_children,
    })
}

fn build_taffy_subtree<'a>(
    tree: &mut TaffyTree<TaffyItemCtx<'a>>,
    node: &'a FlexGridNode,
    is_root: bool,
    root_border_box_width: Pt,
    root_height_override: Option<Pt>,
) -> Option<(TaffyNodeId, Vec<TaffyNodeId>)> {
    let bw = node.style.borders.widths();
    let h_chrome = bw.horizontal().raw() + node.style.padding.horizontal().raw();
    let content_ref_width = if is_root {
        Some(Pt((root_border_box_width.raw() - h_chrome).max(0.0)))
    } else if let Some(spec_w) = node.style.width.resolve(root_border_box_width) {
        let content_w = match node.style.box_sizing {
            CssBoxSizing::BorderBox => (spec_w.raw() - h_chrome).max(0.0),
            CssBoxSizing::ContentBox => spec_w.raw().max(0.0),
        };
        Some(Pt(content_w))
    } else {
        Some(Pt((root_border_box_width.raw() - h_chrome).max(0.0)))
    };

    let parent_areas = node.style.grid_template_areas();
    let mut child_ids = Vec::with_capacity(node.children.len());
    for item in &node.children {
        let id = match item {
            FlexGridItem::FlexGrid(nested) => {
                let (nested_id, _) = build_taffy_subtree(
                    tree,
                    nested,
                    false,
                    content_ref_width.unwrap_or(root_border_box_width),
                    None,
                )?;
                if !parent_areas.areas.is_empty()
                    && nested.style.grid_area().is_some()
                    && let Ok(existing) = tree.style(nested_id).cloned()
                {
                    let mut patched = existing;
                    apply_grid_area_placement(&parent_areas.areas, &nested.style, &mut patched);
                    let _ = tree.set_style(nested_id, patched);
                }
                nested_id
            }
            FlexGridItem::Block(block) => {
                let mut style =
                    to_taffy_style(&block.style, false, false, false, content_ref_width);
                if !parent_areas.areas.is_empty() {
                    apply_grid_area_placement(&parent_areas.areas, &block.style, &mut style);
                }
                tree.new_leaf_with_context(style, TaffyItemCtx::Block(block))
                    .ok()?
            }
            FlexGridItem::Table(table) => {
                let mut style = to_taffy_style(&table.style, false, true, false, content_ref_width);
                if !parent_areas.areas.is_empty() {
                    apply_grid_area_placement(&parent_areas.areas, &table.style, &mut style);
                }
                tree.new_leaf_with_context(style, TaffyItemCtx::Table(table))
                    .ok()?
            }
            FlexGridItem::Replaced(replaced) => {
                let mut style = to_taffy_replaced_style(replaced, content_ref_width);
                if !parent_areas.areas.is_empty() {
                    apply_grid_area_placement(&parent_areas.areas, &replaced.style, &mut style);
                }
                tree.new_leaf_with_context(style, TaffyItemCtx::Replaced(replaced))
                    .ok()?
            }
        };
        child_ids.push(id);
    }

    let mut container_style =
        to_taffy_style(&node.style, true, false, false, Some(root_border_box_width));
    if matches!(
        node.style.display,
        CssDisplay::Grid | CssDisplay::InlineGrid
    ) && !parent_areas.areas.is_empty()
    {
        while container_style.grid_template_columns.len() < usize::from(parent_areas.num_columns) {
            container_style
                .grid_template_columns
                .push(GridTemplateComponent::Single(TrackSizingFunction::AUTO));
        }
        while container_style.grid_template_rows.len() < usize::from(parent_areas.num_rows) {
            container_style
                .grid_template_rows
                .push(GridTemplateComponent::Single(TrackSizingFunction::AUTO));
        }
    }
    if is_root {
        // Outer margins & width are already resolved by Pagedom's BFC; lock root border-box width.
        container_style.margin = tf::Rect::zero();
        container_style.box_sizing = tf::BoxSizing::BorderBox;
        container_style.size.width = Dimension::length(root_border_box_width.raw().max(1.0));
        if let Some(h) = root_height_override {
            container_style.size.height = Dimension::length(h.raw().max(0.0));
        }
        container_style.min_size.width = Dimension::AUTO;
        container_style.max_size.width = Dimension::AUTO;
    }

    let root_id = tree.new_with_children(container_style, &child_ids).ok()?;
    let _ = tree.set_node_context(root_id, Some(TaffyItemCtx::Container(node)));
    Some((root_id, child_ids))
}

#[allow(clippy::too_many_lines)]
fn measure_taffy_leaf(
    ctx: &TaffyItemCtx<'_>,
    known_dimensions: Size<Option<f32>>,
    available_space: Size<AvailableSpace>,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> Size<f32> {
    let key = match ctx {
        TaffyItemCtx::Container(_) => return Size::ZERO,
        TaffyItemCtx::Block(block) => MeasureKey {
            kind: 0,
            node_ptr: std::ptr::from_ref(*block) as usize,
            known_w: known_dimensions.width.map(f32_bits),
            known_h: known_dimensions.height.map(f32_bits),
            avail_w: AvailKey::from_space(available_space.width),
            avail_h: AvailKey::from_space(available_space.height),
        },
        TaffyItemCtx::Table(table) => MeasureKey {
            kind: 1,
            node_ptr: std::ptr::from_ref(*table) as usize,
            known_w: known_dimensions.width.map(f32_bits),
            known_h: known_dimensions.height.map(f32_bits),
            avail_w: AvailKey::from_space(available_space.width),
            avail_h: AvailKey::from_space(available_space.height),
        },
        TaffyItemCtx::Replaced(replaced) => MeasureKey {
            kind: 2,
            node_ptr: std::ptr::from_ref(*replaced) as usize,
            known_w: known_dimensions.width.map(f32_bits),
            known_h: known_dimensions.height.map(f32_bits),
            avail_w: AvailKey::from_space(available_space.width),
            avail_h: AvailKey::from_space(available_space.height),
        },
    };
    if let Some(&cached) = session.measure_cache.get(&key) {
        return cached;
    }

    let size = match ctx {
        TaffyItemCtx::Container(_) => Size::ZERO,
        TaffyItemCtx::Block(block) => {
            let (raw_min, raw_max) =
                measure_block_content_intrinsic_widths_cached(block, session, font_cx, layout_cx);
            let content_w = if let Some(kw) = known_dimensions.width {
                let bw = block.style.borders.widths();
                let h_inset = bw.horizontal().raw() + block.style.padding.horizontal().raw();
                (kw - h_inset).max(0.0)
            } else {
                match block.style.width {
                    SizeValue::MinContent => raw_min,
                    SizeValue::MaxContent => raw_max,
                    SizeValue::FitContent => match available_space.width {
                        AvailableSpace::MinContent => raw_min,
                        AvailableSpace::MaxContent => raw_max,
                        AvailableSpace::Definite(avail) => raw_min.max(raw_max.min(avail.max(0.0))),
                    },
                    _ => match available_space.width {
                        AvailableSpace::MinContent => raw_min,
                        AvailableSpace::MaxContent => raw_max,
                        AvailableSpace::Definite(avail) => {
                            let avail = avail.max(0.0);
                            raw_max.min(avail).max(raw_min.min(avail))
                        }
                    },
                }
            };
            let content_h = if let Some(kh) = known_dimensions.height {
                let bw = block.style.borders.widths();
                (kh - bw.vertical().raw() - block.style.padding.vertical().raw()).max(0.0)
            } else if block.is_hr {
                1.0
            } else {
                measure_block_children_height_cached(
                    block,
                    Pt(content_w.max(1.0)),
                    session,
                    font_cx,
                    layout_cx,
                )
            };
            Size {
                width: content_w.max(0.0),
                height: content_h.max(0.0),
            }
        }
        TaffyItemCtx::Table(table) => {
            let table_ptr = std::ptr::from_ref(*table) as usize;
            let (raw_min, raw_max) =
                if let Some(&cached) = session.table_intrinsic_widths.get(&table_ptr) {
                    cached
                } else {
                    let widths = measure_table_intrinsic_widths(table, font_cx, layout_cx);
                    session.table_intrinsic_widths.insert(table_ptr, widths);
                    widths
                };
            let bw = table.style.borders.widths();
            let h_chrome = table.style.margin.horizontal().raw()
                + bw.horizontal().raw()
                + table.style.padding.horizontal().raw();
            let min_c = (raw_min - h_chrome).max(0.0);
            let max_c = (raw_max - h_chrome).max(min_c);

            let content_w = if let Some(kw) = known_dimensions.width {
                let t_h_inset = bw.horizontal().raw() + table.style.padding.horizontal().raw();
                (kw - t_h_inset).max(0.0)
            } else {
                match available_space.width {
                    AvailableSpace::MinContent => min_c,
                    AvailableSpace::MaxContent => max_c,
                    AvailableSpace::Definite(avail) => {
                        let avail = avail.max(1.0);
                        max_c.min(avail).max(min_c.min(avail))
                    }
                }
            };
            let clamped_w = content_w.max(1.0);
            let h_key = (table_ptr, f32_bits(clamped_w));
            let h = if let Some(&(cached_h, _, _)) = session.table_layout_cache.get(&h_key) {
                cached_h
            } else {
                let mut local_collector = session
                    .container_collector
                    .is_some()
                    .then(crate::ContainerSizeCollector::new);
                let (computed_h, frags) = layout_unpaginated_table(
                    table,
                    Pt::ZERO,
                    Pt(clamped_w),
                    font_cx,
                    layout_cx,
                    local_collector.as_mut(),
                );
                session
                    .table_layout_cache
                    .insert(h_key, (computed_h, Some(frags), local_collector));
                computed_h
            };
            Size {
                width: content_w.max(0.0),
                height: h.max(0.0),
            }
        }
        TaffyItemCtx::Replaced(replaced) => {
            let nat_w = replaced
                .attr_width
                .unwrap_or(replaced.natural_width)
                .raw()
                .max(1.0);
            let nat_h = replaced
                .attr_height
                .unwrap_or(replaced.natural_height)
                .raw()
                .max(1.0);
            let ratio = replaced.style.aspect_ratio().unwrap_or(nat_w / nat_h);

            let bw = replaced.style.borders.widths();
            let h_inset = bw.horizontal().raw() + replaced.style.padding.horizontal().raw();
            let v_inset = bw.vertical().raw() + replaced.style.padding.vertical().raw();

            let known_width = known_dimensions.width.map(|w| (w - h_inset).max(0.0));
            let known_height = known_dimensions.height.map(|h| (h - v_inset).max(0.0));

            let (w, h) = match (known_width, known_height) {
                (Some(w), Some(h)) => (w, h),
                (Some(w), None) => (w, if ratio > 0.0 { w / ratio } else { nat_h }),
                (None, Some(h)) => (if ratio > 0.0 { h * ratio } else { nat_w }, h),
                (None, None) => match available_space.width {
                    AvailableSpace::MinContent | AvailableSpace::MaxContent => (nat_w, nat_h),
                    AvailableSpace::Definite(avail) => {
                        let avail = avail.max(0.0);
                        if nat_w > avail
                            && avail > 0.0
                            && !matches!(replaced.style.max_width(), SizeValue::Auto)
                        {
                            (avail, if ratio > 0.0 { avail / ratio } else { nat_h })
                        } else {
                            (nat_w, nat_h)
                        }
                    }
                },
            };
            Size {
                width: w.max(0.0),
                height: h.max(0.0),
            }
        }
    };

    session.measure_cache.insert(key, size);
    size
}

/// Computes content-box `(min_content, max_content)` width of a `BlockNode`'s children
/// (excluding the block's own margin/border/padding, because Taffy adds those).
fn measure_block_content_intrinsic_widths_cached(
    block: &BlockNode,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> (f32, f32) {
    let block_ptr = std::ptr::from_ref(block) as usize;
    if let Some(&cached) = session.block_content_intrinsic_widths.get(&block_ptr) {
        return cached;
    }

    let mut min_w = 0.0_f32;
    let mut max_w = 0.0_f32;
    for child in &block.children {
        let (c_min, c_max) = match child {
            BlockChild::Inline { items, style, .. } => {
                let child_ptr = std::ptr::from_ref(child) as usize;
                session.inline_widths(child_ptr, items, style, font_cx, layout_cx)
            }
            BlockChild::Block(b) => {
                measure_block_intrinsic_widths_cached(b, session, font_cx, layout_cx)
            }
            BlockChild::Table(t) => {
                let t_ptr = std::ptr::from_ref(t) as usize;
                if let Some(&cached) = session.table_intrinsic_widths.get(&t_ptr) {
                    cached
                } else {
                    let widths = measure_table_intrinsic_widths(t, font_cx, layout_cx);
                    session.table_intrinsic_widths.insert(t_ptr, widths);
                    widths
                }
            }
            BlockChild::FlexGrid(fg) => {
                measure_flex_grid_intrinsic_widths_cached(fg, session, font_cx, layout_cx)
            }
            BlockChild::Replaced(r) => measure_replaced_intrinsic_widths(r),
            BlockChild::RunningElement { .. } => (0.0, 0.0),
        };
        min_w = min_w.max(c_min);
        max_w = max_w.max(c_max);
    }

    let res = (min_w, max_w);
    session
        .block_content_intrinsic_widths
        .insert(block_ptr, res);
    res
}

fn measure_block_intrinsic_widths_cached(
    block: &BlockNode,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> (f32, f32) {
    let block_ptr = std::ptr::from_ref(block) as usize;
    if let Some(&cached) = session.block_intrinsic_widths.get(&block_ptr) {
        return cached;
    }

    let bw = block.style.borders.widths();
    let chrome = block.style.margin.horizontal().raw()
        + bw.horizontal().raw()
        + block.style.padding.horizontal().raw();

    let res = if let SizeValue::Length(pt) = block.style.width {
        let w = pt.raw().max(0.0) + chrome;
        (w, w)
    } else {
        let (min_w, max_w) =
            measure_block_content_intrinsic_widths_cached(block, session, font_cx, layout_cx);
        (min_w + chrome, max_w + chrome)
    };

    session.block_intrinsic_widths.insert(block_ptr, res);
    res
}

/// Computes outer `(min_content, max_content)` width of a [`FlexGridNode`] (for tables or nested containers).
pub(crate) fn measure_flex_grid_intrinsic_widths(
    node: &FlexGridNode,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> (f32, f32) {
    let mut session = TaffySession::new();
    measure_flex_grid_intrinsic_widths_cached(node, &mut session, font_cx, layout_cx)
}

fn measure_flex_grid_intrinsic_widths_cached(
    node: &FlexGridNode,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> (f32, f32) {
    let fg_ptr = std::ptr::from_ref(node) as usize;
    if let Some(&cached) = session.fg_intrinsic_widths.get(&fg_ptr) {
        return cached;
    }

    let bw = node.style.borders.widths();
    let chrome = node.style.margin.horizontal().raw()
        + bw.horizontal().raw()
        + node.style.padding.horizontal().raw();

    let res = if let SizeValue::Length(pt) = node.style.width {
        let w = match node.style.box_sizing {
            CssBoxSizing::BorderBox => pt.raw().max(0.0) + node.style.margin.horizontal().raw(),
            CssBoxSizing::ContentBox => pt.raw().max(0.0) + chrome,
        };
        (w, w)
    } else {
        let is_row = matches!(
            node.style.display,
            CssDisplay::Grid | CssDisplay::InlineGrid
        ) || matches!(
            node.style.flex_direction(),
            CssFlexDirection::Row | CssFlexDirection::RowReverse
        );

        let gap_x = match node.style.column_gap() {
            SizeValue::Length(pt) => pt.raw().max(0.0),
            SizeValue::Calc(expr) if expr.is_percent_free() => {
                expr.evaluate(Pt::ZERO).raw().max(0.0)
            }
            SizeValue::Auto
            | SizeValue::MinContent
            | SizeValue::MaxContent
            | SizeValue::FitContent
            | SizeValue::Percent(_)
            | SizeValue::Calc(_) => 0.0,
        };

        let mut min_w = 0.0_f32;
        let mut max_w = 0.0_f32;
        for (idx, item) in node.children.iter().enumerate() {
            let (c_min, c_max) = match item {
                FlexGridItem::FlexGrid(fg) => {
                    measure_flex_grid_intrinsic_widths_cached(fg, session, font_cx, layout_cx)
                }
                FlexGridItem::Block(b) => {
                    measure_block_intrinsic_widths_cached(b, session, font_cx, layout_cx)
                }
                FlexGridItem::Table(t) => {
                    let t_ptr = std::ptr::from_ref(t) as usize;
                    if let Some(&cached) = session.table_intrinsic_widths.get(&t_ptr) {
                        cached
                    } else {
                        let widths = measure_table_intrinsic_widths(t, font_cx, layout_cx);
                        session.table_intrinsic_widths.insert(t_ptr, widths);
                        widths
                    }
                }
                FlexGridItem::Replaced(r) => measure_replaced_intrinsic_widths(r),
            };
            if is_row {
                min_w = min_w.max(c_min);
                if idx > 0 {
                    max_w += gap_x;
                }
                max_w += c_max;
            } else {
                min_w = min_w.max(c_min);
                max_w = max_w.max(c_max);
            }
        }

        (min_w + chrome, max_w + chrome)
    };

    session.fg_intrinsic_widths.insert(fg_ptr, res);
    res
}

/// Computes unpaginated height of a `BlockNode`'s children without allocating `Fragment`s.
#[allow(clippy::too_many_lines)]
fn measure_block_children_height_cached(
    block: &BlockNode,
    width: Pt,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> f32 {
    let block_ptr = std::ptr::from_ref(block) as usize;
    let key = (block_ptr, f32_bits(width.raw()));
    if let Some(&cached) = session.block_children_height_cache.get(&key) {
        return cached;
    }

    let mut cursor_y = 0.0_f32;
    let mut pending_margin = Pt::ZERO;
    let mut has_prev = false;

    for child in &block.children {
        match child {
            BlockChild::RunningElement { .. } => {}
            BlockChild::Inline { items, style, .. } => {
                let child_ptr = std::ptr::from_ref(child) as usize;
                let Some(h) =
                    session.inline_height(child_ptr, items, style, width, font_cx, layout_cx)
                else {
                    continue;
                };
                if has_prev && pending_margin.raw() > 0.0 {
                    cursor_y += pending_margin.raw();
                    pending_margin = Pt::ZERO;
                }
                cursor_y += h;
                has_prev = true;
            }
            BlockChild::Block(child_block) => {
                if matches!(
                    child_block.style.position(),
                    pagedom_css::Position::Absolute | pagedom_css::Position::Fixed
                ) {
                    continue;
                }
                if has_prev {
                    cursor_y +=
                        collapse_margins(pending_margin, child_block.style.margin.top).raw();
                } else {
                    cursor_y += child_block.style.margin.top.raw();
                }

                let bw_box =
                    Pt((width.raw() - child_block.style.margin.horizontal().raw()).max(1.0));
                let b_edges = child_block.style.borders.widths();
                let inner_w = Pt((bw_box.raw()
                    - b_edges.horizontal().raw()
                    - child_block.style.padding.horizontal().raw())
                .max(1.0));
                let top_chrome = b_edges.top.raw() + child_block.style.padding.top.raw();
                let bottom_chrome = b_edges.bottom.raw() + child_block.style.padding.bottom.raw();

                let inner_h = if child_block.is_hr {
                    1.0
                } else {
                    measure_block_children_height_cached(
                        child_block,
                        inner_w,
                        session,
                        font_cx,
                        layout_cx,
                    )
                };
                let natural_box_h = top_chrome + inner_h + bottom_chrome;
                let box_h = resolve_block_target_height(
                    &child_block.style,
                    natural_box_h,
                    top_chrome + bottom_chrome,
                );

                cursor_y += box_h;
                pending_margin = child_block.style.margin.bottom;
                has_prev = true;
            }
            BlockChild::FlexGrid(fg) => {
                if has_prev {
                    cursor_y += collapse_margins(pending_margin, fg.style.margin.top).raw();
                } else {
                    cursor_y += fg.style.margin.top.raw();
                }

                let fg_h =
                    measure_flex_grid_height_with_session(fg, width, session, font_cx, layout_cx);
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

                let t_ptr = std::ptr::from_ref(nested_table) as usize;
                let h_key = (t_ptr, f32_bits(width.raw()));
                let t_h = if let Some(&(cached_h, _, _)) = session.table_layout_cache.get(&h_key) {
                    cached_h
                } else {
                    let mut local_collector = session
                        .container_collector
                        .is_some()
                        .then(crate::ContainerSizeCollector::new);
                    let (computed_h, frags) = layout_unpaginated_table(
                        nested_table,
                        Pt::ZERO,
                        width,
                        font_cx,
                        layout_cx,
                        local_collector.as_mut(),
                    );
                    session
                        .table_layout_cache
                        .insert(h_key, (computed_h, Some(frags), local_collector));
                    computed_h
                };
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

                let (r_h, _) = layout_replaced_unpaginated(replaced, Pt::ZERO, width);
                cursor_y += r_h;
                pending_margin = replaced.style.margin.bottom;
                has_prev = true;
            }
        }
    }

    session.block_children_height_cache.insert(key, cursor_y);
    cursor_y
}

fn measure_flex_grid_height_with_session(
    node: &FlexGridNode,
    container_width: Pt,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> f32 {
    let (border_box_w, _) = resolve_outer_flex_grid_box(&node.style, Pt::ZERO, container_width);
    let key = (
        std::ptr::from_ref(node) as usize,
        f32_bits(border_box_w.raw()),
    );
    if let Some(&cached) = session.fg_height_cache.get(&key) {
        return cached;
    }

    let h = compute_taffy_tree(node, border_box_w, session, font_cx, layout_cx)
        .and_then(|computed| computed.tree.layout(computed.root).ok().copied())
        .map_or(0.0, |l| l.size.height.max(0.0));
    session.fg_height_cache.insert(key, h);
    h
}

/// Unpaginated block/inline/nested-table/flex-grid flow relative to `(origin_x, 0.0)`,
/// reusing cached `PreparedInline`s and nested `FlexGrid` measurements from `session`.
#[allow(clippy::too_many_lines)]
fn layout_children_cached(
    children: &[BlockChild],
    origin_x: Pt,
    width: Pt,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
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
                let child_ptr = std::ptr::from_ref(child) as usize;
                let mut prepared =
                    session.take_or_prepare_inline(child_ptr, items, style, font_cx, layout_cx);
                let lines = prepared.break_lines(width);
                session.prepared_inlines.insert(child_ptr, prepared);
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
                    layout_children_cached(
                        &block.children,
                        inner_x,
                        inner_w,
                        session,
                        font_cx,
                        layout_cx,
                    )
                };
                let natural_box_h = top_chrome + inner_h + bottom_chrome;
                let box_h = resolve_block_target_height(
                    &block.style,
                    natural_box_h,
                    top_chrome + bottom_chrome,
                );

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
                                session.container_collector.as_mut(),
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
                if block.style.container_type() != pagedom_css::ContainerType::Normal
                    && let Some(c) = session.container_collector.as_mut()
                {
                    let content_h = Pt((box_h - top_chrome - bottom_chrome).max(0.0));
                    c.record(block.node_id, &block.style, inner_w, content_h);
                }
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

                let (fg_h, mut fg_frags) = layout_unpaginated_flex_grid_with_session(
                    fg, origin_x, width, None, session, font_cx, layout_cx,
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

                let t_ptr = std::ptr::from_ref(nested_table) as usize;
                let h_key = (t_ptr, f32_bits(width.raw()));
                let (t_h, t_frags) = if let Some((cached_h, frags_slot, collected_slot)) =
                    session.table_layout_cache.get_mut(&h_key)
                    && let Some(mut frags) = frags_slot.take()
                {
                    let h_val = *cached_h;
                    let collected = collected_slot.take();
                    if let (Some(dst), Some(src)) =
                        (session.container_collector.as_mut(), collected)
                    {
                        dst.extend_from(src);
                    }
                    if origin_x.raw() != 0.0 || cursor_y != 0.0 {
                        translate_fragments(&mut frags, origin_x.raw(), cursor_y);
                    }
                    (h_val, frags)
                } else {
                    let (h, mut frags) = layout_unpaginated_table(
                        nested_table,
                        origin_x,
                        width,
                        font_cx,
                        layout_cx,
                        session.container_collector.as_mut(),
                    );
                    if cursor_y != 0.0 {
                        translate_fragments(&mut frags, 0.0, cursor_y);
                    }
                    (h, frags)
                };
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

/// Measures the full unsplit height of a [`FlexGridNode`] at `container_width`.
pub(crate) fn measure_flex_grid_height(
    node: &FlexGridNode,
    container_width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> f32 {
    let mut session = TaffySession::new();
    measure_flex_grid_height_with_session(node, container_width, &mut session, font_cx, layout_cx)
}

/// Measures the minimum starting height of a [`FlexGridNode`] (its first row/band + top chrome).
pub(crate) fn measure_flex_grid_min_start_height(
    node: &FlexGridNode,
    container_width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> f32 {
    let (border_box_w, _) = resolve_outer_flex_grid_box(&node.style, Pt::ZERO, container_width);
    let mut session = TaffySession::new();
    let Some(computed) = compute_taffy_tree(node, border_box_w, &mut session, font_cx, layout_cx)
    else {
        return 0.0;
    };
    let root_h = computed
        .tree
        .layout(computed.root)
        .map_or(0.0, |l| l.size.height.max(0.0));
    if node.style.break_inside == BreakRule::Avoid || computed.direct_children.is_empty() {
        return root_h;
    }

    let bands = group_direct_children_into_bands(&computed);
    bands.first().map_or(root_h, |b| b.bottom.max(0.0))
}

/// Lays out a [`FlexGridNode`] without page splitting (for table cells & nested unsplit boxes).
pub(crate) fn layout_unpaginated_flex_grid(
    node: &FlexGridNode,
    container_x: Pt,
    container_width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
    collector: Option<&mut crate::ContainerSizeCollector>,
) -> (f32, Vec<Fragment>) {
    layout_unpaginated_flex_grid_with_override(
        node,
        container_x,
        container_width,
        None,
        font_cx,
        layout_cx,
        collector,
    )
}

pub(crate) fn layout_unpaginated_flex_grid_with_override(
    node: &FlexGridNode,
    container_x: Pt,
    container_width: Pt,
    override_box: Option<BoxOverride>,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
    collector: Option<&mut crate::ContainerSizeCollector>,
) -> (f32, Vec<Fragment>) {
    let mut session = TaffySession::new_with_recording(collector.is_some());
    let res = layout_unpaginated_flex_grid_with_session(
        node,
        container_x,
        container_width,
        override_box,
        &mut session,
        font_cx,
        layout_cx,
    );
    if let (Some(dst), Some(src)) = (collector, session.container_collector.take()) {
        dst.extend_from(src);
    }
    res
}

fn layout_unpaginated_flex_grid_with_session(
    node: &FlexGridNode,
    container_x: Pt,
    container_width: Pt,
    override_box: Option<BoxOverride>,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> (f32, Vec<Fragment>) {
    let (border_box_w, border_box_x) = resolve_outer_flex_grid_box_with_override(
        &node.style,
        container_x,
        container_width,
        override_box,
    );
    let Some(computed) = compute_taffy_tree_with_height(
        node,
        border_box_w,
        override_box.and_then(|o| o.height),
        session,
        font_cx,
        layout_cx,
    ) else {
        return (0.0, Vec::new());
    };
    let total_h = computed
        .tree
        .layout(computed.root)
        .map_or(0.0, |l| l.size.height.max(0.0));

    if node.style.container_type() != pagedom_css::ContainerType::Normal
        && let Some(c) = session.container_collector.as_mut()
    {
        let bw = node.style.borders.widths();
        let cw = Pt((border_box_w.raw()
            - bw.horizontal().raw()
            - node.style.padding.horizontal().raw())
        .max(0.0));
        let ch = Pt((total_h - bw.vertical().raw() - node.style.padding.vertical().raw()).max(0.0));
        c.record(node.node_id, &node.style, cw, ch);
    }

    let mut out = Vec::new();
    emit_taffy_node_unsplit(
        &computed.tree,
        computed.root,
        border_box_x.raw(),
        0.0,
        session,
        font_cx,
        layout_cx,
        &mut out,
    );
    (total_h, out)
}

/// Lays out and paginates a [`FlexGridNode`] across pages with row/band-level and
/// multi-column item fragmentation.
pub(crate) fn layout_flex_grid_paginated(
    paginator: &mut Paginator<'_>,
    node: &FlexGridNode,
    container_x: Pt,
    container_width: Pt,
) -> Result<(), LayoutError> {
    layout_flex_grid_paginated_with_override(paginator, node, container_x, container_width, None)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn layout_flex_grid_paginated_with_override(
    paginator: &mut Paginator<'_>,
    node: &FlexGridNode,
    mut container_x: Pt,
    mut container_width: Pt,
    override_box: Option<BoxOverride>,
) -> Result<(), LayoutError> {
    let style = &node.style;
    let zero_v = override_box.is_some_and(|o| o.zero_vertical_margins);
    let eff_margin_top = if zero_v { Pt::ZERO } else { style.margin.top };
    let eff_margin_bottom = if zero_v {
        Pt::ZERO
    } else {
        style.margin.bottom
    };

    let initial_ox = paginator.current_page().style.margin.left;
    let initial_cw = paginator.current_page().style.content_width();
    let matches_page_box = (container_x.raw() - initial_ox.raw()).abs() < 0.05
        && (container_width.raw() - initial_cw.raw()).abs() < 0.05;

    let switched = paginator.switch_page_name(style.page())?;
    paginator.apply_forced_break(style.break_before)?;
    if (switched || style.break_before.is_forced()) && matches_page_box {
        container_x = paginator.current_page().style.margin.left;
        container_width = paginator.current_page().style.content_width();
    }

    paginator.record_element_counter_reset(style);

    let (mut border_box_w, mut border_box_x) = resolve_outer_flex_grid_box_with_override(
        style,
        container_x,
        container_width,
        override_box,
    );

    let mut session = TaffySession::new_with_recording(paginator.container_collector.is_some());

    // Per CSS Flexbox §3 / Grid §3: `inline-flex` / `inline-grid` with `width: auto`
    // shrink-to-fit their content clamped to the available width.
    if override_box.and_then(|o| o.width).is_none()
        && matches!(
            style.display,
            CssDisplay::InlineFlex | CssDisplay::InlineGrid
        )
        && matches!(style.width, SizeValue::Auto)
    {
        let (_, max_w) = measure_flex_grid_intrinsic_widths_cached(
            node,
            &mut session,
            paginator.font_cx,
            &mut paginator.layout_cx,
        );
        let avail = (container_width.raw() - style.margin.horizontal().raw()).max(1.0);
        border_box_w = Pt(max_w.min(avail).max(1.0));
        if let Some(max_lim) = style.max_width().resolve(container_width) {
            let bw = style.borders.widths();
            let h_chrome = bw.horizontal().raw() + style.padding.horizontal().raw();
            let cap = match style.box_sizing {
                CssBoxSizing::BorderBox => max_lim.raw(),
                CssBoxSizing::ContentBox => max_lim.raw() + h_chrome,
            };
            border_box_w = Pt(border_box_w.raw().min(cap.max(1.0)));
        }
        if let Some(min_lim) = style.min_width().resolve(container_width) {
            let bw = style.borders.widths();
            let h_chrome = bw.horizontal().raw() + style.padding.horizontal().raw();
            let floor = match style.box_sizing {
                CssBoxSizing::BorderBox => min_lim.raw(),
                CssBoxSizing::ContentBox => min_lim.raw() + h_chrome,
            };
            border_box_w = Pt(border_box_w.raw().max(floor.min(avail)));
        }
        if style.margin_left_auto() && style.margin_right_auto() {
            border_box_x =
                Pt(container_x.raw()
                    + ((container_width.raw() - border_box_w.raw()).max(0.0)) * 0.5);
        } else if style.margin_left_auto() {
            let right_edge = container_x.raw() + container_width.raw() - style.margin.right.raw();
            border_box_x = Pt((right_edge - border_box_w.raw()).max(container_x.raw()));
        }
    }

    let Some(computed) = compute_taffy_tree_with_height(
        node,
        border_box_w,
        override_box.and_then(|o| o.height),
        &mut session,
        paginator.font_cx,
        &mut paginator.layout_cx,
    ) else {
        return Ok(());
    };
    let total_h = computed
        .tree
        .layout(computed.root)
        .map_or(0.0, |l| l.size.height.max(0.0));

    if node.style.container_type() != pagedom_css::ContainerType::Normal
        && let Some(c) = paginator.container_collector.as_mut()
    {
        let bw = node.style.borders.widths();
        let cw = Pt((border_box_w.raw()
            - bw.horizontal().raw()
            - node.style.padding.horizontal().raw())
        .max(0.0));
        let ch = Pt((total_h - bw.vertical().raw() - node.style.padding.vertical().raw()).max(0.0));
        c.record(node.node_id, &node.style, cw, ch);
    }

    // Check `break-inside: avoid` before committing top margin.
    if paginator.page_has_content {
        let margin_gap = paginator.peek_collapsed_margin(eff_margin_top);
        let remaining = paginator.remaining_height();
        let page_h = paginator.current_page().style.content_height().raw();
        if style.break_inside == BreakRule::Avoid
            && margin_gap + total_h > remaining + 0.05
            && total_h <= page_h + 0.05
        {
            paginator.new_page()?;
            if matches_page_box {
                let new_x = paginator.current_page().style.margin.left;
                let dx = new_x.raw() - container_x.raw();
                border_box_x = Pt(border_box_x.raw() + dx);
                container_x = new_x;
            }
        }
    }

    paginator.apply_collapsed_margin(eff_margin_top);

    if let Some(id) = &node.id {
        let (_, origin_y) = paginator.content_origin();
        paginator.record_anchor(
            id,
            border_box_x,
            Pt(origin_y.raw() + paginator.cursor_y.raw()),
        );
    }

    // Fast path: the entire Flex/Grid container fits on the current page!
    if total_h <= paginator.remaining_height() + 0.05 || computed.direct_children.is_empty() {
        let (_, origin_y) = paginator.content_origin();
        let top_y = origin_y.raw() + paginator.cursor_y.raw();
        let mut frags = Vec::new();
        emit_taffy_node_unsplit(
            &computed.tree,
            computed.root,
            border_box_x.raw(),
            top_y,
            &mut session,
            paginator.font_cx,
            &mut paginator.layout_cx,
            &mut frags,
        );
        if let (Some(dst), Some(src)) = (
            paginator.container_collector.as_mut(),
            session.container_collector.take(),
        ) {
            dst.extend_from(src);
        }
        record_taffy_bookmarks_and_anchors(
            &computed.tree,
            computed.root,
            border_box_x.raw(),
            top_y,
            paginator,
        );
        paginator.current_page_mut().fragments.extend(frags);
        paginator.cursor_y = Pt(paginator.cursor_y.raw() + total_h);
        if total_h > 0.0 || has_visible_box(style, &node.background_layers) {
            paginator.page_has_content = true;
        }
        paginator.pending_margin_bottom =
            crate::block::collapse_margins(paginator.pending_margin_bottom, eff_margin_bottom);
        if style.break_after.is_forced() && paginator.page_has_content {
            paginator.apply_forced_break(style.break_after)?;
        }
        return Ok(());
    }

    // Fragmented multi-page path: slice the container chrome and emit row/track bands across pages.
    let bw = style.borders.widths();
    let top_chrome = bw.top.raw() + style.padding.top.raw();
    let bottom_chrome = bw.bottom.raw() + style.padding.bottom.raw();
    let has_chrome = has_active_layer(style, &node.background_layers);

    if has_chrome {
        paginator.open_box_slice(border_box_x, border_box_w, style, &node.background_layers);
    }
    if top_chrome > 0.0 {
        paginator.cursor_y = Pt(paginator.cursor_y.raw() + top_chrome);
        paginator.pending_margin_bottom = Pt::ZERO;
        paginator.page_has_content = true;
    }

    let bands = group_direct_children_into_bands(&computed);
    let mut page_h = paginator.current_page().style.content_height().raw();
    let mut prev_band_bottom = top_chrome;

    for (band_idx, band) in bands.iter().enumerate() {
        let band_h = (band.bottom - band.top).max(0.0);
        let inter_gap = (band.top - prev_band_bottom).max(0.0);

        // Inspect direct children in this band for pagination rules.
        let mut band_avoid_inside = false;
        let mut band_break_before = BreakRule::Auto;
        let mut band_break_after = BreakRule::Auto;
        let mut band_page_name: Option<&str> = None;
        let mut min_start_h: f32 = 14.0;
        let mut has_font_metric = false;
        for &child_id in &band.items {
            if let Some(ctx) = computed.tree.get_node_context(child_id) {
                let cs = match ctx {
                    TaffyItemCtx::Container(n) => &n.style,
                    TaffyItemCtx::Block(n) => &n.style,
                    TaffyItemCtx::Table(n) => &n.style,
                    TaffyItemCtx::Replaced(n) => &n.style,
                };
                if cs.break_inside == BreakRule::Avoid {
                    band_avoid_inside = true;
                }
                if cs.break_before.is_forced() {
                    band_break_before = cs.break_before;
                }
                if cs.break_after.is_forced() {
                    band_break_after = cs.break_after;
                }
                if band_page_name.is_none() && cs.page().is_some() {
                    band_page_name = cs.page();
                }
                let lh = cs.resolved_line_height().raw().max(1.0);
                if !has_font_metric || lh < min_start_h {
                    min_start_h = lh;
                    has_font_metric = true;
                }
            }
        }
        let page_before_break = paginator.current_page_index();
        let mut forced_new_page = false;
        if let Some(pname) = band_page_name {
            if paginator.switch_page_name(Some(pname))? {
                forced_new_page = true;
            }
        }
        if band_break_before.is_forced() && (band_idx > 0 || paginator.page_has_content) {
            paginator.apply_forced_break(band_break_before)?;
            if paginator.current_page_index() > page_before_break {
                forced_new_page = true;
            }
        }
        let effective_gap = if forced_new_page {
            page_h = paginator.current_page().style.content_height().raw();
            if matches_page_box {
                let new_x = paginator.current_page().style.margin.left;
                let dx = new_x.raw() - container_x.raw();
                border_box_x = Pt(border_box_x.raw() + dx);
                container_x = new_x;
            }
            0.0
        } else {
            inter_gap
        };
        let band_splittable = !band_avoid_inside
            && band.items.iter().any(|&id| {
                !matches!(
                    computed.tree.get_node_context(id),
                    Some(TaffyItemCtx::Replaced(_))
                )
            });

        if effective_gap + band_h <= paginator.remaining_height() + 0.05 {
            // Whole band fits on the current page.
            paginator.cursor_y = Pt(paginator.cursor_y.raw() + effective_gap);
            emit_band_unsplit(
                paginator,
                &computed.tree,
                band,
                border_box_x.raw(),
                &mut session,
            );
            paginator.cursor_y = Pt(paginator.cursor_y.raw() + band_h);
            if band_h > 0.0 || effective_gap > 0.0 {
                paginator.page_has_content = true;
            }
        } else if (!band_splittable || paginator.remaining_height() < min_start_h)
            && band_h <= page_h + 0.05
            && paginator.page_has_content
        {
            // Atomic / avoid band or insufficient room for first line: move whole band to next page.
            paginator.new_page()?;
            page_h = paginator.current_page().style.content_height().raw();
            if matches_page_box {
                let new_x = paginator.current_page().style.margin.left;
                let dx = new_x.raw() - container_x.raw();
                border_box_x = Pt(border_box_x.raw() + dx);
                container_x = new_x;
            }
            emit_band_unsplit(
                paginator,
                &computed.tree,
                band,
                border_box_x.raw(),
                &mut session,
            );
            paginator.cursor_y = Pt(paginator.cursor_y.raw() + band_h);
            if band_h > 0.0 {
                paginator.page_has_content = true;
            }
        } else {
            // Tall splittable band (or band taller than a full page): fragment items across pages!
            if paginator.page_has_content && paginator.remaining_height() < min_start_h {
                paginator.new_page()?;
                page_h = paginator.current_page().style.content_height().raw();
                if matches_page_box {
                    let new_x = paginator.current_page().style.margin.left;
                    let dx = new_x.raw() - container_x.raw();
                    border_box_x = Pt(border_box_x.raw() + dx);
                    container_x = new_x;
                }
            } else {
                paginator.cursor_y = Pt(paginator.cursor_y.raw() + effective_gap);
            }

            let start_page_idx = paginator.current_page_index();
            let start_cursor_y = paginator.cursor_y;
            let saved_boxes = std::mem::take(&mut paginator.active_boxes);
            let mut max_end_page = start_page_idx;
            let mut max_end_y = start_cursor_y;
            let mut any_band_content = paginator.page_has_content;

            for &child_taffy_id in &band.items {
                let Ok(&child_layout) = computed.tree.layout(child_taffy_id) else {
                    continue;
                };
                let child_x = Pt(border_box_x.raw() + child_layout.location.x);
                let child_w = Pt(child_layout.size.width.max(1.0));
                let item_y_offset = (child_layout.location.y - band.top).max(0.0);

                paginator.set_cursor(
                    start_page_idx,
                    Pt(start_cursor_y.raw() + item_y_offset),
                    any_band_content,
                );

                if let Some(ctx) = computed.tree.get_node_context(child_taffy_id) {
                    layout_taffy_item_paginated(paginator, ctx, child_x, child_w)?;
                }

                any_band_content |= paginator.page_has_content;
                let end_page = paginator.current_page_index();
                let end_y = paginator.cursor_y;
                if end_page > max_end_page
                    || (end_page == max_end_page && end_y.raw() > max_end_y.raw())
                {
                    max_end_page = end_page;
                    max_end_y = end_y;
                }
            }

            paginator.restore_boxes_after_band(saved_boxes, start_page_idx, max_end_page);
            paginator.set_cursor(max_end_page, max_end_y, any_band_content || band_h > 0.0);
        }

        if band_break_after.is_forced() && paginator.page_has_content {
            paginator.apply_forced_break(band_break_after)?;
        }

        prev_band_bottom = band.bottom;
    }

    if let (Some(dst), Some(src)) = (
        paginator.container_collector.as_mut(),
        session.container_collector.take(),
    ) {
        dst.extend_from(src);
    }

    if bottom_chrome > 0.0 {
        paginator.cursor_y = Pt(paginator.cursor_y.raw() + bottom_chrome);
        paginator.page_has_content = true;
    }

    if has_chrome {
        paginator.close_box_slice();
    }

    paginator.pending_margin_bottom =
        crate::block::collapse_margins(paginator.pending_margin_bottom, eff_margin_bottom);
    if style.break_after.is_forced() && paginator.page_has_content {
        paginator.apply_forced_break(style.break_after)?;
    }

    Ok(())
}

fn layout_taffy_item_paginated(
    paginator: &mut Paginator<'_>,
    ctx: &TaffyItemCtx<'_>,
    item_x: Pt,
    item_w: Pt,
) -> Result<(), LayoutError> {
    match ctx {
        TaffyItemCtx::Container(nested) => {
            // Strip outer horizontal margins/width since Taffy already placed `item_x`/`item_w`.
            let ov = BoxOverride {
                zero_horizontal_margins: true,
                clear_horizontal_auto: true,
                zero_vertical_margins: true,
                width: Some(item_w),
                height: None,
                box_sizing: Some(CssBoxSizing::BorderBox),
            };
            layout_flex_grid_paginated_with_override(paginator, nested, item_x, item_w, Some(ov))
        }
        TaffyItemCtx::Block(block) => {
            let ov = BoxOverride {
                zero_horizontal_margins: true,
                clear_horizontal_auto: true,
                zero_vertical_margins: true,
                width: Some(item_w),
                height: None,
                box_sizing: Some(CssBoxSizing::BorderBox),
            };
            paginator.layout_block_with_override(block, item_x, item_w, false, Some(ov))
        }
        TaffyItemCtx::Table(table) => {
            let ov = BoxOverride {
                zero_horizontal_margins: true,
                clear_horizontal_auto: true,
                zero_vertical_margins: true,
                width: Some(item_w),
                height: None,
                box_sizing: None,
            };
            layout_table_paginated_with_override(paginator, table, item_x, item_w, Some(ov))
        }
        TaffyItemCtx::Replaced(replaced) => {
            let ov = BoxOverride {
                zero_horizontal_margins: true,
                clear_horizontal_auto: false,
                zero_vertical_margins: true,
                width: Some(item_w),
                height: None,
                box_sizing: Some(CssBoxSizing::BorderBox),
            };
            paginator.layout_replaced_with_override(replaced, item_x, item_w, Some(ov))
        }
    }
}

struct VisualBand {
    top: f32,
    bottom: f32,
    items: Vec<TaffyNodeId>,
}

fn group_direct_children_into_bands(computed: &ComputedTaffy<'_>) -> Vec<VisualBand> {
    let mut positioned: Vec<(f32, f32, f32, TaffyNodeId)> = computed
        .direct_children
        .iter()
        .filter_map(|&id| {
            let l = computed.tree.layout(id).ok()?;
            Some((
                l.location.y,
                l.location.y + l.size.height.max(0.0),
                l.location.x,
                id,
            ))
        })
        .collect();

    positioned.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.2.total_cmp(&b.2)));

    let mut bands: Vec<VisualBand> = Vec::new();
    for (top, bottom, _x, id) in positioned {
        if let Some(last) = bands.last_mut()
            && top < last.bottom - 0.5
        {
            last.bottom = last.bottom.max(bottom);
            last.items.push(id);
            continue;
        }
        bands.push(VisualBand {
            top,
            bottom,
            items: vec![id],
        });
    }
    bands
}

fn emit_band_unsplit(
    paginator: &mut Paginator<'_>,
    tree: &TaffyTree<TaffyItemCtx<'_>>,
    band: &VisualBand,
    container_x: f32,
    session: &mut TaffySession,
) {
    let (_, origin_y) = paginator.content_origin();
    let band_origin_y = origin_y.raw() + paginator.cursor_y.raw();
    let mut frags = Vec::new();
    for &child_id in &band.items {
        if let Ok(layout) = tree.layout(child_id) {
            let abs_x = container_x + layout.location.x;
            let abs_y = band_origin_y + (layout.location.y - band.top);
            emit_taffy_node_unsplit_at(
                tree,
                child_id,
                abs_x,
                abs_y,
                session,
                paginator.font_cx,
                &mut paginator.layout_cx,
                &mut frags,
            );
            record_taffy_bookmarks_and_anchors(tree, child_id, abs_x, abs_y, paginator);
        }
    }
    paginator.current_page_mut().fragments.extend(frags);
}

fn record_block_tree_bookmarks_and_anchors(
    block: &BlockNode,
    x: Pt,
    y: Pt,
    paginator: &mut Paginator<'_>,
) {
    if let Some(id) = &block.id {
        paginator.record_anchor(id, x, y);
    }
    if let Some(bm) = &block.bookmark {
        paginator.record_bookmark(bm, x, y);
    }
    for child in &block.children {
        match child {
            BlockChild::Block(b) => record_block_tree_bookmarks_and_anchors(b, x, y, paginator),
            BlockChild::FlexGrid(fg) => {
                if let Some(id) = &fg.id {
                    paginator.record_anchor(id, x, y);
                }
                for item in &fg.children {
                    record_flex_grid_item_bookmarks_and_anchors(item, x, y, paginator);
                }
            }
            _ => {}
        }
    }
}

fn record_flex_grid_item_bookmarks_and_anchors(
    item: &FlexGridItem,
    x: Pt,
    y: Pt,
    paginator: &mut Paginator<'_>,
) {
    match item {
        FlexGridItem::Block(b) => record_block_tree_bookmarks_and_anchors(b, x, y, paginator),
        FlexGridItem::FlexGrid(fg) => {
            if let Some(id) = &fg.id {
                paginator.record_anchor(id, x, y);
            }
            for child in &fg.children {
                record_flex_grid_item_bookmarks_and_anchors(child, x, y, paginator);
            }
        }
        FlexGridItem::Replaced(r) => {
            if let Some(id) = &r.id {
                paginator.record_anchor(id, x, y);
            }
        }
        FlexGridItem::Table(_) => {}
    }
}

fn record_taffy_bookmarks_and_anchors(
    tree: &TaffyTree<TaffyItemCtx<'_>>,
    node_id: TaffyNodeId,
    abs_x: f32,
    abs_y: f32,
    paginator: &mut Paginator<'_>,
) {
    let Some(ctx) = tree.get_node_context(node_id) else {
        return;
    };
    match ctx {
        TaffyItemCtx::Container(fg) => {
            if let Some(id) = &fg.id {
                paginator.record_anchor(id, Pt(abs_x), Pt(abs_y));
            }
            if let Ok(children) = tree.children(node_id) {
                for child_id in children {
                    if let Ok(cl) = tree.layout(child_id) {
                        record_taffy_bookmarks_and_anchors(
                            tree,
                            child_id,
                            abs_x + cl.location.x,
                            abs_y + cl.location.y,
                            paginator,
                        );
                    }
                }
            }
        }
        TaffyItemCtx::Block(block) => {
            record_block_tree_bookmarks_and_anchors(block, Pt(abs_x), Pt(abs_y), paginator);
        }
        TaffyItemCtx::Replaced(replaced) => {
            if let Some(id) = &replaced.id {
                paginator.record_anchor(id, Pt(abs_x), Pt(abs_y));
            }
        }
        TaffyItemCtx::Table(_) => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_taffy_node_unsplit(
    tree: &TaffyTree<TaffyItemCtx<'_>>,
    node_id: TaffyNodeId,
    abs_x: f32,
    abs_y: f32,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
    out: &mut Vec<Fragment>,
) {
    emit_taffy_node_unsplit_at(
        tree, node_id, abs_x, abs_y, session, font_cx, layout_cx, out,
    );
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn emit_taffy_node_unsplit_at(
    tree: &TaffyTree<TaffyItemCtx<'_>>,
    node_id: TaffyNodeId,
    abs_x: f32,
    abs_y: f32,
    session: &mut TaffySession,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
    out: &mut Vec<Fragment>,
) {
    let Ok(layout) = tree.layout(node_id) else {
        return;
    };
    let w = layout.size.width.max(0.0);
    let h = layout.size.height.max(0.0);

    let Some(ctx) = tree.get_node_context(node_id) else {
        return;
    };

    match ctx {
        TaffyItemCtx::Container(fg) => {
            if fg.style.container_type() != pagedom_css::ContainerType::Normal
                && let Some(c) = session.container_collector.as_mut()
            {
                let bw = fg.style.borders.widths();
                let cw =
                    Pt((w - bw.horizontal().raw() - fg.style.padding.horizontal().raw()).max(0.0));
                let ch = Pt((h - bw.vertical().raw() - fg.style.padding.vertical().raw()).max(0.0));
                c.record(fg.node_id, &fg.style, cw, ch);
            }
            let mut inner = Vec::new();
            if let Ok(children) = tree.children(node_id) {
                for child_id in children {
                    if let Ok(cl) = tree.layout(child_id) {
                        emit_taffy_node_unsplit_at(
                            tree,
                            child_id,
                            abs_x + cl.location.x,
                            abs_y + cl.location.y,
                            session,
                            font_cx,
                            layout_cx,
                            &mut inner,
                        );
                    }
                }
            }
            let box_rect = Rect {
                x: Pt(abs_x),
                y: Pt(abs_y),
                width: Pt(w),
                height: Pt(h),
            };
            wrap_unpaginated_box(box_rect, &fg.style, &fg.background_layers, inner, out);
        }
        TaffyItemCtx::Block(block) => {
            if block.style.container_type() != pagedom_css::ContainerType::Normal
                && let Some(c) = session.container_collector.as_mut()
            {
                let bw = block.style.borders.widths();
                let cw = Pt(
                    (w - bw.horizontal().raw() - block.style.padding.horizontal().raw()).max(0.0),
                );
                let ch =
                    Pt((h - bw.vertical().raw() - block.style.padding.vertical().raw()).max(0.0));
                c.record(block.node_id, &block.style, cw, ch);
            }
            let mut inner = Vec::new();
            if !block.is_hr {
                let bw = block.style.borders.widths();
                let inner_x = Pt(abs_x + bw.left.raw() + block.style.padding.left.raw());
                let inner_y = abs_y + bw.top.raw() + block.style.padding.top.raw();
                let inner_w = Pt((w
                    - bw.horizontal().raw()
                    - block.style.padding.horizontal().raw())
                .max(1.0));
                let (_, mut inner_frags) = layout_children_cached(
                    &block.children,
                    inner_x,
                    inner_w,
                    session,
                    font_cx,
                    layout_cx,
                );
                translate_fragments(&mut inner_frags, 0.0, inner_y);
                inner = inner_frags;
            }
            let box_rect = Rect {
                x: Pt(abs_x),
                y: Pt(abs_y),
                width: Pt(w),
                height: Pt(h),
            };
            wrap_unpaginated_box(box_rect, &block.style, &block.background_layers, inner, out);
        }
        TaffyItemCtx::Table(table) => {
            let table_ptr = std::ptr::from_ref(*table) as usize;
            let clamped_w = w.max(1.0);
            let h_key = (table_ptr, f32_bits(clamped_w));
            let t_frags = if let Some((_, frags_slot, collected_slot)) =
                session.table_layout_cache.get_mut(&h_key)
                && let Some(mut frags) = frags_slot.take()
            {
                let collected = collected_slot.take();
                if let (Some(dst), Some(src)) = (session.container_collector.as_mut(), collected) {
                    dst.extend_from(src);
                }
                if abs_x != 0.0 || abs_y != 0.0 {
                    translate_fragments(&mut frags, abs_x, abs_y);
                }
                frags
            } else {
                let (_, mut frags) = layout_unpaginated_table(
                    table,
                    Pt(abs_x),
                    Pt(clamped_w),
                    font_cx,
                    layout_cx,
                    session.container_collector.as_mut(),
                );
                if abs_y != 0.0 {
                    translate_fragments(&mut frags, 0.0, abs_y);
                }
                frags
            };
            out.extend(t_frags);
        }
        TaffyItemCtx::Replaced(replaced) => {
            let bw = replaced.style.borders.widths();
            let box_rect = Rect {
                x: Pt(abs_x),
                y: Pt(abs_y),
                width: Pt(w),
                height: Pt(h),
            };
            let mut inner = Vec::new();
            if replaced.style.visibility == Visibility::Visible {
                let content_rect = Rect {
                    x: Pt(abs_x + bw.left.raw() + replaced.style.padding.left.raw()),
                    y: Pt(abs_y + bw.top.raw() + replaced.style.padding.top.raw()),
                    width: Pt((w
                        - bw.horizontal().raw()
                        - replaced.style.padding.horizontal().raw())
                    .max(1.0)),
                    height: Pt(
                        (h - bw.vertical().raw() - replaced.style.padding.vertical().raw())
                            .max(1.0),
                    ),
                };
                let (draw_rect, clip_rect) = crate::media::compute_object_fit(
                    content_rect,
                    replaced.natural_width,
                    replaced.natural_height,
                    replaced.style.object_fit,
                    replaced.style.object_position(),
                );
                inner.push(Fragment {
                    rect: draw_rect,
                    kind: FragmentKind::Image {
                        source: replaced.source.clone(),
                        clip_rect,
                    },
                    tag: replaced.tag,
                });
            }
            wrap_unpaginated_box(
                box_rect,
                &replaced.style,
                &replaced.background_layers,
                inner,
                out,
            );
            let _ = layout_replaced_unpaginated;
        }
    }
}

/// Resolves outer border-box `(width, x)` of a Flex/Grid container inside its parent BFC.
fn resolve_outer_flex_grid_box(
    style: &ComputedStyle,
    container_x: Pt,
    container_width: Pt,
) -> (Pt, Pt) {
    resolve_outer_flex_grid_box_with_override(style, container_x, container_width, None)
}

fn resolve_outer_flex_grid_box_with_override(
    style: &ComputedStyle,
    container_x: Pt,
    container_width: Pt,
    override_box: Option<BoxOverride>,
) -> (Pt, Pt) {
    let zero_h = override_box.is_some_and(|o| o.zero_horizontal_margins);
    let clear_h_auto = override_box.is_some_and(|o| o.clear_horizontal_auto);
    let eff_margin_left = if zero_h { Pt::ZERO } else { style.margin.left };
    let eff_margin_right = if zero_h { Pt::ZERO } else { style.margin.right };
    let eff_margin_h = eff_margin_left.raw() + eff_margin_right.raw();
    let eff_margin_left_auto = !clear_h_auto && style.margin_left_auto();
    let eff_margin_right_auto = !clear_h_auto && style.margin_right_auto();
    let eff_box_sizing = override_box
        .and_then(|o| o.box_sizing)
        .unwrap_or(style.box_sizing);

    let bw = style.borders.widths();
    let h_chrome = bw.horizontal().raw() + style.padding.horizontal().raw();
    let avail_border_box = (container_width.raw() - eff_margin_h).max(1.0);

    let mut border_box_w = if let Some(spec_w) = override_box
        .and_then(|o| o.width)
        .or_else(|| style.width.resolve(container_width))
    {
        let raw = match eff_box_sizing {
            CssBoxSizing::BorderBox => spec_w.raw(),
            CssBoxSizing::ContentBox => spec_w.raw() + h_chrome,
        };
        raw.min(avail_border_box).max(1.0)
    } else {
        avail_border_box
    };

    if let Some(max_w) = style.max_width().resolve(container_width) {
        let cap = match eff_box_sizing {
            CssBoxSizing::BorderBox => max_w.raw(),
            CssBoxSizing::ContentBox => max_w.raw() + h_chrome,
        };
        border_box_w = border_box_w.min(cap.max(1.0));
    }
    if let Some(min_w) = style.min_width().resolve(container_width) {
        let floor = match eff_box_sizing {
            CssBoxSizing::BorderBox => min_w.raw(),
            CssBoxSizing::ContentBox => min_w.raw() + h_chrome,
        };
        border_box_w = border_box_w.max(floor.min(avail_border_box));
    }

    let border_box_x = if eff_margin_left_auto && eff_margin_right_auto {
        Pt(container_x.raw() + ((container_width.raw() - border_box_w).max(0.0)) * 0.5)
    } else if eff_margin_left_auto {
        let right_edge = container_x.raw() + container_width.raw() - eff_margin_right.raw();
        Pt((right_edge - border_box_w).max(container_x.raw()))
    } else {
        Pt(container_x.raw() + eff_margin_left.raw())
    };

    (Pt(border_box_w), border_box_x)
}

fn to_taffy_replaced_style(
    replaced: &ReplacedNode,
    parent_content_width: Option<Pt>,
) -> TaffyStyle {
    let mut style = to_taffy_style(&replaced.style, false, false, true, parent_content_width);
    let (nat_w, nat_h) = resolve_replaced_content_size(replaced, Pt(10000.0), None);
    if style.aspect_ratio.is_none() && nat_h.raw() > 0.0 {
        style.aspect_ratio = Some(nat_w.raw() / nat_h.raw());
    }
    if matches!(replaced.style.width, SizeValue::Auto)
        && let Some(aw) = replaced.attr_width
    {
        style.size.width = Dimension::length(aw.raw());
    }
    if matches!(replaced.style.height, SizeValue::Auto)
        && let Some(ah) = replaced.attr_height
    {
        style.size.height = Dimension::length(ah.raw());
    }
    style
}

fn apply_grid_area_placement(
    areas: &[pagedom_css::GridTemplateArea],
    css: &ComputedStyle,
    style: &mut TaffyStyle,
) {
    let Some(area_name) = css.grid_area() else {
        return;
    };
    let Some(area) = areas.iter().find(|a| a.name == area_name) else {
        return;
    };
    if css.grid_row_start() == CssGridLinePlacement::Auto {
        style.grid_row.start =
            GridPlacement::from_line_index(i16::try_from(area.row_start).unwrap_or(i16::MAX));
    }
    if css.grid_row_end() == CssGridLinePlacement::Auto {
        style.grid_row.end =
            GridPlacement::from_line_index(i16::try_from(area.row_end).unwrap_or(i16::MAX));
    }
    if css.grid_column_start() == CssGridLinePlacement::Auto {
        style.grid_column.start =
            GridPlacement::from_line_index(i16::try_from(area.column_start).unwrap_or(i16::MAX));
    }
    if css.grid_column_end() == CssGridLinePlacement::Auto {
        style.grid_column.end =
            GridPlacement::from_line_index(i16::try_from(area.column_end).unwrap_or(i16::MAX));
    }
}

#[allow(clippy::too_many_lines)]
fn to_taffy_style(
    css: &ComputedStyle,
    is_container: bool,
    is_table: bool,
    is_replaced: bool,
    parent_content_width: Option<Pt>,
) -> TaffyStyle {
    let display = if is_container {
        match css.display {
            CssDisplay::Grid | CssDisplay::InlineGrid => tf::Display::Grid,
            _ => tf::Display::Flex,
        }
    } else {
        tf::Display::Block
    };

    let bw = css.borders.widths();
    let position = match *css.position() {
        pagedom_css::Position::Absolute => tf::Position::Absolute,
        _ => tf::Position::Relative,
    };
    let inset = if position == tf::Position::Absolute {
        tf::Rect {
            left: inset_to_lpa(css.left(), parent_content_width),
            right: inset_to_lpa(css.right(), parent_content_width),
            top: inset_to_lpa(css.top(), None),
            bottom: inset_to_lpa(css.bottom(), None),
        }
    } else {
        tf::Rect::auto()
    };

    TaffyStyle {
        display,
        position,
        inset,
        item_is_table: is_table,
        item_is_replaced: is_replaced,
        box_sizing: match css.box_sizing {
            CssBoxSizing::ContentBox => tf::BoxSizing::ContentBox,
            CssBoxSizing::BorderBox => tf::BoxSizing::BorderBox,
        },
        size: Size {
            width: size_to_dim(&css.width, parent_content_width),
            height: size_to_dim(&css.height, None),
        },
        min_size: Size {
            width: size_to_dim(css.min_width(), parent_content_width),
            height: size_to_dim(css.min_height(), None),
        },
        max_size: Size {
            width: size_to_dim(css.max_width(), parent_content_width),
            height: size_to_dim(css.max_height(), None),
        },
        aspect_ratio: css.aspect_ratio(),
        margin: tf::Rect {
            left: if css.margin_left_auto() {
                LengthPercentageAuto::AUTO
            } else {
                LengthPercentageAuto::length(css.margin.left.raw())
            },
            right: if css.margin_right_auto() {
                LengthPercentageAuto::AUTO
            } else {
                LengthPercentageAuto::length(css.margin.right.raw())
            },
            top: if css.margin_top_auto() {
                LengthPercentageAuto::AUTO
            } else {
                LengthPercentageAuto::length(css.margin.top.raw())
            },
            bottom: if css.margin_bottom_auto() {
                LengthPercentageAuto::AUTO
            } else {
                LengthPercentageAuto::length(css.margin.bottom.raw())
            },
        },
        padding: tf::Rect {
            left: LengthPercentage::length(css.padding.left.raw().max(0.0)),
            right: LengthPercentage::length(css.padding.right.raw().max(0.0)),
            top: LengthPercentage::length(css.padding.top.raw().max(0.0)),
            bottom: LengthPercentage::length(css.padding.bottom.raw().max(0.0)),
        },
        border: tf::Rect {
            left: LengthPercentage::length(bw.left.raw().max(0.0)),
            right: LengthPercentage::length(bw.right.raw().max(0.0)),
            top: LengthPercentage::length(bw.top.raw().max(0.0)),
            bottom: LengthPercentage::length(bw.bottom.raw().max(0.0)),
        },
        flex_direction: match (
            css.flex_direction(),
            css.direction == pagedom_css::Direction::Rtl,
        ) {
            (CssFlexDirection::Row, false) | (CssFlexDirection::RowReverse, true) => {
                tf::FlexDirection::Row
            }
            (CssFlexDirection::Row, true) | (CssFlexDirection::RowReverse, false) => {
                tf::FlexDirection::RowReverse
            }
            (CssFlexDirection::Column, _) => tf::FlexDirection::Column,
            (CssFlexDirection::ColumnReverse, _) => tf::FlexDirection::ColumnReverse,
        },
        flex_wrap: match css.flex_wrap() {
            CssFlexWrap::NoWrap => tf::FlexWrap::NoWrap,
            CssFlexWrap::Wrap => tf::FlexWrap::Wrap,
            CssFlexWrap::WrapReverse => tf::FlexWrap::WrapReverse,
        },
        flex_grow: css.flex_grow(),
        flex_shrink: css.flex_shrink(),
        flex_basis: size_to_dim(css.flex_basis(), parent_content_width),
        justify_content: Some(match css.justify_content() {
            CssJustifyContent::FlexStart => tf::JustifyContent::FlexStart,
            CssJustifyContent::FlexEnd => tf::JustifyContent::FlexEnd,
            CssJustifyContent::Center => tf::JustifyContent::Center,
            CssJustifyContent::SpaceBetween => tf::JustifyContent::SpaceBetween,
            CssJustifyContent::SpaceAround => tf::JustifyContent::SpaceAround,
            CssJustifyContent::SpaceEvenly => tf::JustifyContent::SpaceEvenly,
            CssJustifyContent::Stretch => tf::JustifyContent::Stretch,
        }),
        align_items: Some(match css.align_items() {
            CssAlignItems::Stretch => tf::AlignItems::Stretch,
            CssAlignItems::FlexStart => tf::AlignItems::FlexStart,
            CssAlignItems::FlexEnd => tf::AlignItems::FlexEnd,
            CssAlignItems::Center => tf::AlignItems::Center,
            CssAlignItems::Baseline => tf::AlignItems::Baseline,
        }),
        align_self: match css.align_self() {
            CssAlignSelf::Auto => None,
            CssAlignSelf::Stretch => Some(tf::AlignSelf::Stretch),
            CssAlignSelf::FlexStart => Some(tf::AlignSelf::FlexStart),
            CssAlignSelf::FlexEnd => Some(tf::AlignSelf::FlexEnd),
            CssAlignSelf::Center => Some(tf::AlignSelf::Center),
            CssAlignSelf::Baseline => Some(tf::AlignSelf::Baseline),
        },
        align_content: Some(match css.align_content() {
            CssAlignContent::Stretch => tf::AlignContent::Stretch,
            CssAlignContent::FlexStart => tf::AlignContent::FlexStart,
            CssAlignContent::FlexEnd => tf::AlignContent::FlexEnd,
            CssAlignContent::Center => tf::AlignContent::Center,
            CssAlignContent::SpaceBetween => tf::AlignContent::SpaceBetween,
            CssAlignContent::SpaceAround => tf::AlignContent::SpaceAround,
            CssAlignContent::SpaceEvenly => tf::AlignContent::SpaceEvenly,
        }),
        justify_items: Some(match css.justify_items() {
            CssJustifyItems::Stretch => tf::AlignItems::Stretch,
            CssJustifyItems::Start => tf::AlignItems::Start,
            CssJustifyItems::End => tf::AlignItems::End,
            CssJustifyItems::Center => tf::AlignItems::Center,
        }),
        justify_self: match css.justify_self() {
            CssJustifySelf::Auto => None,
            CssJustifySelf::Start => Some(tf::AlignSelf::Start),
            CssJustifySelf::End => Some(tf::AlignSelf::End),
            CssJustifySelf::Center => Some(tf::AlignSelf::Center),
            CssJustifySelf::Stretch => Some(tf::AlignSelf::Stretch),
        },
        gap: Size {
            width: size_to_lp(css.column_gap(), parent_content_width),
            height: size_to_lp(css.row_gap(), None),
        },
        grid_template_columns: css
            .grid_template_columns()
            .iter()
            .map(to_taffy_grid_entry)
            .collect(),
        grid_template_rows: css
            .grid_template_rows()
            .iter()
            .map(to_taffy_grid_entry)
            .collect(),
        grid_auto_columns: css
            .grid_auto_columns()
            .iter()
            .copied()
            .map(to_taffy_track_size)
            .collect(),
        grid_auto_rows: css
            .grid_auto_rows()
            .iter()
            .copied()
            .map(to_taffy_track_size)
            .collect(),
        grid_auto_flow: match css.grid_auto_flow() {
            CssGridAutoFlow::Row => tf::GridAutoFlow::Row,
            CssGridAutoFlow::Column => tf::GridAutoFlow::Column,
            CssGridAutoFlow::RowDense => tf::GridAutoFlow::RowDense,
            CssGridAutoFlow::ColumnDense => tf::GridAutoFlow::ColumnDense,
        },
        grid_column: Line {
            start: to_taffy_grid_placement(css.grid_column_start()),
            end: to_taffy_grid_placement(css.grid_column_end()),
        },
        grid_row: Line {
            start: to_taffy_grid_placement(css.grid_row_start()),
            end: to_taffy_grid_placement(css.grid_row_end()),
        },
        ..TaffyStyle::DEFAULT
    }
}

fn size_to_dim(sz: &SizeValue, reference: Option<Pt>) -> Dimension {
    match sz {
        SizeValue::Auto | SizeValue::MinContent | SizeValue::MaxContent | SizeValue::FitContent => {
            Dimension::AUTO
        }
        SizeValue::Length(pt) => Dimension::length(pt.raw().max(0.0)),
        SizeValue::Percent(pct) => Dimension::percent(*pct / 100.0),
        SizeValue::Calc(expr) => {
            if expr.is_percent_free() {
                Dimension::length(expr.evaluate(Pt::ZERO).raw().max(0.0))
            } else if let Some(ref_pt) = reference {
                Dimension::length(expr.evaluate(ref_pt).raw().max(0.0))
            } else {
                Dimension::AUTO
            }
        }
    }
}

fn inset_to_lpa(iv: &pagedom_css::InsetValue, reference: Option<Pt>) -> LengthPercentageAuto {
    match iv {
        pagedom_css::InsetValue::Auto => LengthPercentageAuto::AUTO,
        pagedom_css::InsetValue::Length(pt) => LengthPercentageAuto::length(pt.raw()),
        pagedom_css::InsetValue::Percent(pct) => LengthPercentageAuto::percent(*pct / 100.0),
        pagedom_css::InsetValue::Calc(expr) => {
            if expr.is_percent_free() {
                LengthPercentageAuto::length(expr.evaluate(Pt::ZERO).raw())
            } else if let Some(ref_pt) = reference {
                LengthPercentageAuto::length(expr.evaluate(ref_pt).raw())
            } else {
                LengthPercentageAuto::AUTO
            }
        }
    }
}

fn size_to_lp(sz: &SizeValue, reference: Option<Pt>) -> LengthPercentage {
    match sz {
        SizeValue::Auto | SizeValue::MinContent | SizeValue::MaxContent | SizeValue::FitContent => {
            LengthPercentage::length(0.0)
        }
        SizeValue::Length(pt) => LengthPercentage::length(pt.raw().max(0.0)),
        SizeValue::Percent(pct) => LengthPercentage::percent(*pct / 100.0),
        SizeValue::Calc(expr) => {
            let ref_pt = reference.unwrap_or(Pt::ZERO);
            LengthPercentage::length(expr.evaluate(ref_pt).raw().max(0.0))
        }
    }
}

fn to_taffy_min_breadth(b: CssGridTrackBreadth) -> MinTrackSizingFunction {
    match b {
        CssGridTrackBreadth::Auto | CssGridTrackBreadth::Fr(_) => MinTrackSizingFunction::AUTO,
        CssGridTrackBreadth::MinContent => MinTrackSizingFunction::MIN_CONTENT,
        CssGridTrackBreadth::MaxContent => MinTrackSizingFunction::MAX_CONTENT,
        CssGridTrackBreadth::Length(pt) => MinTrackSizingFunction::length(pt.raw().max(0.0)),
        CssGridTrackBreadth::Percent(pct) => MinTrackSizingFunction::percent(pct / 100.0),
    }
}

fn to_taffy_max_breadth(b: CssGridTrackBreadth) -> MaxTrackSizingFunction {
    match b {
        CssGridTrackBreadth::Auto => MaxTrackSizingFunction::AUTO,
        CssGridTrackBreadth::MinContent => MaxTrackSizingFunction::MIN_CONTENT,
        CssGridTrackBreadth::MaxContent => MaxTrackSizingFunction::MAX_CONTENT,
        CssGridTrackBreadth::Length(pt) => MaxTrackSizingFunction::length(pt.raw().max(0.0)),
        CssGridTrackBreadth::Percent(pct) => MaxTrackSizingFunction::percent(pct / 100.0),
        CssGridTrackBreadth::Fr(fr) => MaxTrackSizingFunction::fr(fr.max(0.0)),
    }
}

fn to_taffy_track_size(sz: CssGridTrackSize) -> TrackSizingFunction {
    match sz {
        CssGridTrackSize::Single(CssGridTrackBreadth::Fr(fr)) => TrackSizingFunction {
            min: MinTrackSizingFunction::AUTO,
            max: MaxTrackSizingFunction::fr(fr.max(0.0)),
        },
        CssGridTrackSize::Single(b) => TrackSizingFunction {
            min: to_taffy_min_breadth(b),
            max: to_taffy_max_breadth(b),
        },
        CssGridTrackSize::MinMax(min_b, max_b) => TrackSizingFunction {
            min: to_taffy_min_breadth(min_b),
            max: to_taffy_max_breadth(max_b),
        },
    }
}

fn to_taffy_grid_entry(entry: &CssGridTrackEntry) -> GridTemplateComponent<String> {
    match entry {
        CssGridTrackEntry::Single(sz) => GridTemplateComponent::Single(to_taffy_track_size(*sz)),
        CssGridTrackEntry::Repeat(count, tracks) => {
            let rep_count = match count {
                CssGridRepeatCount::Count(n) => RepetitionCount::Count((*n).clamp(1, 1_000)),
                CssGridRepeatCount::AutoFill => RepetitionCount::AutoFill,
                CssGridRepeatCount::AutoFit => RepetitionCount::AutoFit,
            };
            GridTemplateComponent::Repeat(GridTemplateRepetition {
                count: rep_count,
                tracks: tracks.iter().copied().map(to_taffy_track_size).collect(),
                line_names: Vec::new(),
            })
        }
    }
}

fn to_taffy_grid_placement(p: CssGridLinePlacement) -> GridPlacement<String> {
    match p {
        CssGridLinePlacement::Auto => GridPlacement::Auto,
        CssGridLinePlacement::Line(n) => GridPlacement::from_line_index(n.clamp(-1_000, 1_000)),
        CssGridLinePlacement::Span(n) => GridPlacement::Span(n.clamp(1, 1_000)),
    }
}

#[allow(dead_code)]
fn _unused_radii_marker(_: CornerRadii) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FontContext;
    use pagedom_css::{PageStyle, Stylesheet, parser::parse_stylesheet_into, resolve_styles};

    fn parse_first_flex_grid(html: &str) -> FlexGridNode {
        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            parse_stylesheet_into(&css, &mut sheet);
        }
        let style_tree = resolve_styles(&doc, &sheet, PageStyle::default());
        let tag_map = DomTagMap::disabled();
        let mut stack = vec![doc.root()];
        while let Some(id) = stack.pop() {
            if matches!(doc.get(id).data, NodeData::Element(_))
                && is_flex_or_grid(style_tree.get(id).display)
            {
                let mut counters = CounterEnv::default();
                return build_flex_grid_node(
                    &doc,
                    &style_tree,
                    id,
                    false,
                    AssetContext::default(),
                    None,
                    &tag_map,
                    &mut counters,
                );
            }
            let children: Vec<_> = doc.children(id).collect();
            for child in children.into_iter().rev() {
                stack.push(child);
            }
        }
        panic!("no flex or grid container found in test HTML");
    }

    #[test]
    fn f32_bits_normalizes_signed_zero_and_nan() {
        assert_eq!(f32_bits(-0.0), f32_bits(0.0));
        assert_eq!(f32_bits(f32::NAN), f32_bits(-f32::NAN));
        assert_ne!(f32_bits(120.0), f32_bits(120.5));
    }

    #[test]
    fn taffy_session_returns_distinct_heights_for_different_widths() {
        let html = r"
            <style>
              .wrap { display: flex; }
              .text { font-size: 10pt; line-height: 1.4; }
            </style>
            <div class='wrap'>
              <div class='text'>
                Fragmentation-first HTML and CSS Paged Media layout engine written in pure Rust
                with deterministic cross-platform PDF output across x86_64 and WebAssembly targets.
              </div>
            </div>
        ";
        let node = parse_first_flex_grid(html);
        let mut font_cx = FontContext::new();
        let mut layout_cx = LayoutContext::new();
        let mut session = TaffySession::new();

        let FlexGridItem::Block(ref text_block) = node.children[0] else {
            panic!("expected block child");
        };
        let ctx = TaffyItemCtx::Block(text_block);

        let wide = measure_taffy_leaf(
            &ctx,
            Size {
                width: Some(420.0),
                height: None,
            },
            Size {
                width: AvailableSpace::Definite(420.0),
                height: AvailableSpace::MaxContent,
            },
            &mut session,
            font_cx.as_parley_mut(),
            &mut layout_cx,
        );
        let narrow = measure_taffy_leaf(
            &ctx,
            Size {
                width: Some(110.0),
                height: None,
            },
            Size {
                width: AvailableSpace::Definite(110.0),
                height: AvailableSpace::MaxContent,
            },
            &mut session,
            font_cx.as_parley_mut(),
            &mut layout_cx,
        );
        let fixed_h = measure_taffy_leaf(
            &ctx,
            Size {
                width: Some(110.0),
                height: Some(37.5),
            },
            Size {
                width: AvailableSpace::Definite(110.0),
                height: AvailableSpace::Definite(37.5),
            },
            &mut session,
            font_cx.as_parley_mut(),
            &mut layout_cx,
        );

        assert!(
            narrow.height > wide.height * 2.0,
            "narrow height ({}) should be much taller than wide height ({})",
            narrow.height,
            wide.height
        );
        assert!((fixed_h.height - 37.5).abs() < 0.01);
        assert_eq!(session.prepared_inlines.len(), 1);
        assert_eq!(session.inline_height_cache.len(), 2);
        assert_eq!(session.measure_cache.len(), 3);
    }

    #[test]
    fn taffy_session_caches_nested_grid_and_flex_and_is_deterministic() {
        let html = r"
            <style>
              .grid { display: grid; grid-template-columns: 150pt 1fr; gap: 16pt; align-items: start; }
              .sidebar { padding: 8pt; }
              .chips { display: flex; flex-wrap: wrap; gap: 4pt; }
              .chip { display: inline-block; padding: 2pt 6pt; font-size: 8pt; }
              .job-header { display: flex; justify-content: space-between; gap: 8pt; }
            </style>
            <div class='grid'>
              <aside class='sidebar'>
                <div class='chips'>
                  <span class='chip'>Rust</span>
                  <span class='chip'>WebAssembly</span>
                  <span class='chip'>Typography</span>
                  <span class='chip'>CSS Grid</span>
                </div>
              </aside>
              <main>
                <div class='job-header'>
                  <span>Staff Systems Engineer</span>
                  <span>2023-2026</span>
                </div>
                <p>Built a deterministic pure-Rust layout engine with cached intrinsic sizing.</p>
              </main>
            </div>
        ";
        let node = parse_first_flex_grid(html);
        let mut font_cx = FontContext::new();
        let mut layout_cx = LayoutContext::new();

        let mut session = TaffySession::new();
        let computed = compute_taffy_tree(
            &node,
            Pt(500.0),
            &mut session,
            font_cx.as_parley_mut(),
            &mut layout_cx,
        )
        .expect("compute taffy tree");

        let left_layout = *computed.tree.layout(computed.direct_children[0]).unwrap();
        let right_layout = *computed.tree.layout(computed.direct_children[1]).unwrap();
        assert!((left_layout.location.x - 0.0).abs() < 0.01);
        assert!((left_layout.size.width - 150.0).abs() < 0.01);
        assert!((right_layout.location.x - 166.0).abs() < 0.01);
        assert!((right_layout.size.width - 334.0).abs() < 0.01);

        assert!(!session.measure_cache.is_empty());
        assert!(!session.prepared_inlines.is_empty());
        assert!(
            session.fg_height_cache.len() >= 2,
            "expected nested .chips and .job-header heights to be cached"
        );

        let (h1, f1) = layout_unpaginated_flex_grid(
            &node,
            Pt(10.0),
            Pt(500.0),
            font_cx.as_parley_mut(),
            &mut layout_cx,
            None,
        );
        let (h2, f2) = layout_unpaginated_flex_grid(
            &node,
            Pt(10.0),
            Pt(500.0),
            font_cx.as_parley_mut(),
            &mut layout_cx,
            None,
        );

        assert_eq!(h1.to_bits(), h2.to_bits());
        assert_eq!(f1.len(), f2.len());
        for (a, b) in f1.iter().zip(&f2) {
            assert_eq!(a.rect.x.raw().to_bits(), b.rect.x.raw().to_bits());
            assert_eq!(a.rect.y.raw().to_bits(), b.rect.y.raw().to_bits());
            assert_eq!(a.rect.width.raw().to_bits(), b.rect.width.raw().to_bits());
            assert_eq!(a.rect.height.raw().to_bits(), b.rect.height.raw().to_bits());
        }
    }

    #[test]
    fn taffy_layout_flex_wrap_and_empty_inline_behavior() {
        let html = r"
            <style>
              .chips { display: flex; flex-wrap: wrap; gap: 4pt; }
              .chip { padding: 2pt 6pt; font-size: 9pt; }
            </style>
            <div class='chips'>
              <div class='chip'></div>
              <div class='chip'>Alpha</div>
              <div class='chip'>Beta</div>
              <div class='chip'>Gamma</div>
              <div class='chip'>Delta</div>
            </div>
        ";
        let node = parse_first_flex_grid(html);
        let mut font_cx = FontContext::new();
        let mut layout_cx = LayoutContext::new();

        let h_wide =
            measure_flex_grid_height(&node, Pt(400.0), font_cx.as_parley_mut(), &mut layout_cx);
        let h_narrow =
            measure_flex_grid_height(&node, Pt(65.0), font_cx.as_parley_mut(), &mut layout_cx);
        assert!(
            h_narrow > h_wide * 2.0,
            "wrapped chips ({h_narrow}) should stack taller than single row ({h_wide})"
        );
    }
}
