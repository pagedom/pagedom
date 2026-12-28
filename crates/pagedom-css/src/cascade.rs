//! CSS Cascade, inheritance, `@page` resolution, and flat-arena [`StyleTree`].

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use cssparser::{Parser, ParserInput};
use pagedom_dom::{Document, NodeData, NodeId};
#[cfg(feature = "parallel")]
use rayon::prelude::*;

use crate::calc::UnitContext;
use crate::modern::{
    BorderCmykColors, ClipCornerRadii, ClipPath, CmykColor, ColumnWidth, PageBleed, PageMarks,
    RawClipPath, RawColumnWidth, RawPageBleed, RawShapeRadius, ShapeRadius, parse_page_bleed,
    parse_page_marks,
};
use crate::parser::{
    Declaration, FontFaceRule, PageGeometryValue, PageRule, Property, Stylesheet,
    parse_inline_declarations, parse_property_from_str, parse_stylesheet,
};
use crate::selector::{BucketKey, DomIndex, PseudoElement, Specificity};
use crate::values::{
    BorderShorthand, ColorValue, FontSizeValue, Length, LineHeightValue, MarginLength,
    RawGridTrackBreadth, RawGridTrackEntry, RawGridTrackSize, SizeLength, parse_box_shorthand,
    parse_length, parse_page_size,
};
use crate::vars::substitute_vars;
use crate::visual::{
    BackgroundImage, BackgroundPosition, BackgroundRepeat, BackgroundSize, BoxShadow, GradientStop,
    LengthOrPercent, ListStyleImage, ListStylePosition, ListStyleType, RadialSize,
    RawBackgroundImage, RawBackgroundPosition, RawBackgroundSize, RawGradientStop, RawRadialSize,
    RawTextDecorationThickness, RawTransformOp, TextDecorationStyle, TextDecorationThickness,
    TextIndent, TransformOp, TransformOrigin,
};
use crate::{
    BorderSide, BorderStyle, Borders, CalcSize, Color, ComputedStyle, ContentValue, CornerRadii,
    Direction, Display, Edges, FloatMode, GridTrackBreadth, GridTrackEntry, GridTrackSize,
    InsetValue, LineHeight, MarginBoxKind, PageStyle, Pt, SizeValue, UnicodeBidi,
};

/// Minimal built-in User-Agent stylesheet providing print-sane HTML defaults.
const UA_STYLESHEET_CSS: &str = r#"
head, style, script, title, meta, link, template { display: none; }
html, body, div, p, h1, h2, h3, h4, h5, h6, ul, ol, blockquote, pre, hr,
section, article, header, footer, main, nav, aside, figure, figcaption { display: block; }
li { display: list-item; }
ul, ol { margin: 6pt 0; padding-inline-start: 24pt; }
ul { list-style-type: disc; }
ul ul { list-style-type: circle; }
ul ul ul { list-style-type: square; }
ol { list-style-type: decimal; }
table { display: table; border-spacing: 2px; }
thead { display: table-header-group; vertical-align: middle; }
tbody { display: table-row-group; vertical-align: middle; }
tfoot { display: table-footer-group; vertical-align: middle; }
tr { display: table-row; vertical-align: middle; }
th, td { display: table-cell; vertical-align: middle; }
col { display: table-column; }
colgroup { display: table-column-group; }
caption { display: table-caption; text-align: center; }
img, svg { display: inline-block; }
span, a, strong, b, em, i, small, code, br, u, s, del, ins, sub, sup, label, bdi, bdo { display: inline; }
body { margin: 0; font-size: 12pt; line-height: 1.4; }
a { color: #1d4ed8; }
u, ins { text-decoration: underline; }
s, del { text-decoration: line-through; }
h1 { font-size: 24pt; font-weight: 700; margin: 12pt 0; break-after: avoid; bookmark-level: 1; }
h2 { font-size: 18pt; font-weight: 700; margin: 10pt 0; break-after: avoid; bookmark-level: 2; }
h3 { font-size: 14pt; font-weight: 700; margin: 8pt 0; break-after: avoid; bookmark-level: 3; }
h4 { font-size: 12pt; font-weight: 700; margin: 6pt 0; break-after: avoid; bookmark-level: 4; }
h5 { font-size: 10pt; font-weight: 700; margin: 4pt 0; break-after: avoid; bookmark-level: 5; }
h6 { font-size: 9pt; font-weight: 700; margin: 4pt 0; break-after: avoid; bookmark-level: 6; }
p { margin: 6pt 0; }
strong, b, th { font-weight: 700; }
th { text-align: center; }
em, i { font-style: italic; }
small { font-size: 0.833em; }
sup { font-size: 0.75em; vertical-align: super; }
sub { font-size: 0.75em; vertical-align: sub; }
code, pre { font-family: monospace; }
pre { white-space: pre; }
::footnote-call { content: counter(footnote); font-size: 0.75em; vertical-align: super; }
::footnote-marker { content: counter(footnote) ". "; }
"#;

/// Multi-bucket rule table keyed by rightmost selector `#id`, `.class`, `tag`, or universal.
#[derive(Default, Debug, PartialEq, Eq)]
struct BucketSet {
    /// Rules whose rightmost compound selector specifies `#id` (case-sensitive).
    by_id: HashMap<String, Vec<(usize, usize)>>,
    /// Rules whose rightmost compound selector specifies `.class` without `#id` (case-sensitive).
    by_class: HashMap<String, Vec<(usize, usize)>>,
    /// Rules whose rightmost compound selector specifies an explicit tag without `#id`/`.class` (lowercased ASCII).
    by_tag: HashMap<String, Vec<(usize, usize)>>,
    /// Rules whose rightmost compound selector has none of `#id`, `.class`, or tag.
    universal: Vec<(usize, usize)>,
}

impl BucketSet {
    fn is_empty(&self) -> bool {
        self.by_id.is_empty()
            && self.by_class.is_empty()
            && self.by_tag.is_empty()
            && self.universal.is_empty()
    }

    fn insert(&mut self, key: BucketKey<'_>, entry: (usize, usize)) {
        match key {
            BucketKey::Id(id) => {
                self.by_id.entry(id.to_string()).or_default().push(entry);
            }
            BucketKey::Class(cls) => {
                self.by_class
                    .entry(cls.to_string())
                    .or_default()
                    .push(entry);
            }
            BucketKey::Tag(t) => {
                self.by_tag
                    .entry(t.to_ascii_lowercase())
                    .or_default()
                    .push(entry);
            }
            BucketKey::Universal => {
                self.universal.push(entry);
            }
        }
    }
}

/// Pre-indexed stylesheet buckets keyed by rightmost selector `#id`/`.class`/`tag` and pseudo-element.
#[derive(Debug, PartialEq, Eq)]
struct RuleIndex {
    normal: BucketSet,
    before: BucketSet,
    after: BucketSet,
    footnote_call: BucketSet,
    footnote_marker: BucketSet,
    first_letter: BucketSet,
    first_line: BucketSet,
    /// `true` if any rule uses structural pseudo-classes or `+`/`~` sibling combinators.
    needs_dom_index: bool,
}

impl RuleIndex {
    fn build(sheet: &Stylesheet) -> Self {
        let mut normal = BucketSet::default();
        let mut before = BucketSet::default();
        let mut after = BucketSet::default();
        let mut footnote_call = BucketSet::default();
        let mut footnote_marker = BucketSet::default();
        let mut first_letter = BucketSet::default();
        let mut first_line = BucketSet::default();
        let mut needs_dom_index = false;

        for (rule_order, rule) in sheet.rules.iter().enumerate() {
            for (sel_idx, selector) in rule.selectors.iter().enumerate() {
                if !needs_dom_index && selector.needs_dom_index() {
                    needs_dom_index = true;
                }
                let target = match selector.pseudo_element {
                    None => &mut normal,
                    Some(PseudoElement::Before) => &mut before,
                    Some(PseudoElement::After) => &mut after,
                    Some(PseudoElement::FootnoteCall) => &mut footnote_call,
                    Some(PseudoElement::FootnoteMarker) => &mut footnote_marker,
                    Some(PseudoElement::FirstLetter) => &mut first_letter,
                    Some(PseudoElement::FirstLine) => &mut first_line,
                };
                target.insert(selector.bucket_key(), (rule_order, sel_idx));
            }
        }
        Self {
            normal,
            before,
            after,
            footnote_call,
            footnote_marker,
            first_letter,
            first_line,
            needs_dom_index,
        }
    }
}

/// Cached author stylesheet & prebuilt cascade indices retained only when `@container` rules exist.
#[derive(Debug, PartialEq)]
struct ContainerCache {
    sheet: Stylesheet,
    author_index: RuleIndex,
    layer_ranks: HashMap<String, usize>,
    dom_index: Option<DomIndex>,
}

/// Builds the CSS Cascade Level 5 total layer order from declared layer paths.
///
/// Sub-layers (`a.b`) rank strictly before direct rules in their parent (`a`),
/// and earlier siblings rank before later siblings. Lower rank = weaker normal layer
/// (and stronger `!important` layer).
pub(crate) fn compute_layer_ranks(declared_layers: &[String]) -> HashMap<String, usize> {
    #[derive(Default)]
    struct LayerNode {
        children: Vec<(String, usize)>,
        full_name: String,
    }

    fn dfs(
        nodes: &[LayerNode],
        idx: usize,
        out: &mut HashMap<String, usize>,
        next_rank: &mut usize,
    ) {
        for &(_, child_idx) in &nodes[idx].children {
            dfs(nodes, child_idx, out, next_rank);
        }
        if !nodes[idx].full_name.is_empty() {
            out.insert(nodes[idx].full_name.clone(), *next_rank);
            *next_rank = next_rank.saturating_add(1);
        }
    }

    if declared_layers.is_empty() {
        return HashMap::new();
    }

    let mut nodes = vec![LayerNode::default()];
    for path in declared_layers {
        let mut cursor = 0_usize;
        let mut accum = String::new();
        for seg in path.split('.') {
            if !accum.is_empty() {
                accum.push('.');
            }
            accum.push_str(seg);
            if let Some(&(_, child_idx)) = nodes[cursor].children.iter().find(|(n, _)| n == seg) {
                cursor = child_idx;
            } else {
                let new_idx = nodes.len();
                nodes.push(LayerNode {
                    children: Vec::new(),
                    full_name: accum.clone(),
                });
                nodes[cursor].children.push((seg.to_string(), new_idx));
                cursor = new_idx;
            }
        }
    }

    let mut ranks = HashMap::new();
    let mut next_rank = 0_usize;
    dfs(&nodes, 0, &mut ranks, &mut next_rank);
    ranks
}

struct CachedUaSheet {
    sheet: Stylesheet,
    index: RuleIndex,
}

fn ua_stylesheet() -> &'static CachedUaSheet {
    static UA: OnceLock<CachedUaSheet> = OnceLock::new();
    UA.get_or_init(|| {
        let sheet = parse_stylesheet(UA_STYLESHEET_CSS);
        let index = RuleIndex::build(&sheet);
        CachedUaSheet { sheet, index }
    })
}

/// Resolved style for a single generated `@page` margin box.
#[derive(Debug, Clone, PartialEq)]
pub struct MarginBoxStyle {
    pub kind: MarginBoxKind,
    pub style: ComputedStyle,
}

/// Fully cascaded `@page` properties for one physical page, including active margin boxes,
/// `@footnote` area styling, pre-press `bleed`/`marks`, and optional exact CMYK background.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedPageStyle {
    pub page: PageStyle,
    pub background_color: Color,
    pub cmyk_background_color: Option<CmykColor>,
    pub bleed: PageBleed,
    pub marks: PageMarks,
    pub page_counter_reset: Option<i32>,
    pub footnote_counter_reset: Option<i32>,
    pub margin_boxes: Vec<MarginBoxStyle>,
    pub footnote_area: ComputedStyle,
}

impl ResolvedPageStyle {
    /// Looks up the cascaded style for a specific margin box, if generated (content != normal/none).
    #[must_use]
    pub fn margin_box(&self, kind: MarginBoxKind) -> Option<&MarginBoxStyle> {
        self.margin_boxes.iter().find(|mb| mb.kind == kind)
    }
}

/// Resolved styles for an entire [`Document`], stored flat and indexed by [`NodeId::index()`].
#[derive(Debug, Clone, PartialEq)]
pub struct StyleTree {
    pub page: PageStyle,
    pub first_page: Option<PageStyle>,
    default_page: PageStyle,
    page_rules: Vec<PageRule>,
    layer_ranks: HashMap<String, usize>,
    font_faces: Vec<FontFaceRule>,
    counter_styles: crate::CounterStyleRegistry,
    properties: crate::PropertyRegistry,
    root_font_size: Pt,
    root_line_height: Pt,
    page_base_style: ComputedStyle,
    page_custom_vars: Option<Arc<HashMap<String, String>>>,
    styles: Vec<Arc<ComputedStyle>>,
    custom_vars: Vec<Option<Arc<HashMap<String, String>>>>,
    before_styles: HashMap<NodeId, Arc<ComputedStyle>>,
    after_styles: HashMap<NodeId, Arc<ComputedStyle>>,
    footnote_call_styles: HashMap<NodeId, Arc<ComputedStyle>>,
    footnote_marker_styles: HashMap<NodeId, Arc<ComputedStyle>>,
    first_letter_styles: HashMap<NodeId, Arc<ComputedStyle>>,
    first_line_styles: HashMap<NodeId, Arc<ComputedStyle>>,
    /// Retained author stylesheet & indices ONLY when `@container` rules are present (zero overhead otherwise).
    container_cache: Option<Arc<ContainerCache>>,
}

impl StyleTree {
    /// Returns the resolved [`ComputedStyle`] for `node_id`.
    #[must_use]
    pub fn get(&self, node_id: NodeId) -> &ComputedStyle {
        &self.styles[node_id.index()]
    }

    /// Returns a shared `Arc<ComputedStyle>` handle for `node_id` (O(1) refcount clone).
    #[must_use]
    pub fn get_arc(&self, node_id: NodeId) -> Arc<ComputedStyle> {
        Arc::clone(&self.styles[node_id.index()])
    }

    /// Substitutes CSS `var(--*)` custom properties inside `raw` using the custom property
    /// scope active at `node_id` (used for inline `<svg>` attributes and `<style>` blocks).
    #[must_use]
    pub fn substitute_vars_for(&self, node_id: NodeId, raw: &str) -> String {
        static EMPTY: OnceLock<HashMap<String, String>> = OnceLock::new();
        if !crate::vars::slice_might_contain_var(raw) {
            return raw.to_string();
        }
        let vars = self
            .custom_vars
            .get(node_id.index())
            .and_then(|opt| opt.as_deref())
            .unwrap_or_else(|| EMPTY.get_or_init(HashMap::new));
        substitute_vars(raw, vars).unwrap_or_else(|| raw.to_string())
    }

    /// Returns the resolved `::before` pseudo-element style for `node_id`, if generated
    /// (`content` is neither `normal` nor `none`).
    #[must_use]
    pub fn before_style(&self, node_id: NodeId) -> Option<&ComputedStyle> {
        self.before_styles.get(&node_id).map(Arc::as_ref)
    }

    /// Returns a shared `Arc<ComputedStyle>` for `::before`, if generated.
    #[must_use]
    pub fn before_style_arc(&self, node_id: NodeId) -> Option<Arc<ComputedStyle>> {
        self.before_styles.get(&node_id).map(Arc::clone)
    }

    /// Returns the resolved `::after` pseudo-element style for `node_id`, if generated
    /// (`content` is neither `normal` nor `none`).
    #[must_use]
    pub fn after_style(&self, node_id: NodeId) -> Option<&ComputedStyle> {
        self.after_styles.get(&node_id).map(Arc::as_ref)
    }

    /// Returns a shared `Arc<ComputedStyle>` for `::after`, if generated.
    #[must_use]
    pub fn after_style_arc(&self, node_id: NodeId) -> Option<Arc<ComputedStyle>> {
        self.after_styles.get(&node_id).map(Arc::clone)
    }

    /// Returns the resolved `::footnote-call` pseudo-element style for a `float: footnote` element.
    #[must_use]
    pub fn footnote_call_style(&self, node_id: NodeId) -> Option<&ComputedStyle> {
        self.footnote_call_styles.get(&node_id).map(Arc::as_ref)
    }

    /// Returns a shared `Arc<ComputedStyle>` for `::footnote-call`, if present.
    #[must_use]
    pub fn footnote_call_style_arc(&self, node_id: NodeId) -> Option<Arc<ComputedStyle>> {
        self.footnote_call_styles.get(&node_id).map(Arc::clone)
    }

    /// Returns the resolved `::footnote-marker` pseudo-element style for a `float: footnote` element.
    #[must_use]
    pub fn footnote_marker_style(&self, node_id: NodeId) -> Option<&ComputedStyle> {
        self.footnote_marker_styles.get(&node_id).map(Arc::as_ref)
    }

    /// Returns a shared `Arc<ComputedStyle>` for `::footnote-marker`, if present.
    #[must_use]
    pub fn footnote_marker_style_arc(&self, node_id: NodeId) -> Option<Arc<ComputedStyle>> {
        self.footnote_marker_styles.get(&node_id).map(Arc::clone)
    }

    /// Returns the resolved `::first-letter` pseudo-element style for `node_id`, if matched.
    #[must_use]
    pub fn first_letter_style(&self, node_id: NodeId) -> Option<&ComputedStyle> {
        self.first_letter_styles.get(&node_id).map(Arc::as_ref)
    }

    /// Returns the resolved `::first-line` pseudo-element style for `node_id`, if matched.
    #[must_use]
    pub fn first_line_style(&self, node_id: NodeId) -> Option<&ComputedStyle> {
        self.first_line_styles.get(&node_id).map(Arc::as_ref)
    }

    /// Returns the parsed `@font-face` rules collected from the document's stylesheets.
    #[must_use]
    pub fn font_faces(&self) -> &[FontFaceRule] {
        &self.font_faces
    }

    /// Returns the resolved `@counter-style` registry for this stylesheet.
    #[must_use]
    pub fn counter_styles(&self) -> &crate::CounterStyleRegistry {
        &self.counter_styles
    }

    /// Returns the resolved `@property` registry for this stylesheet.
    #[must_use]
    pub fn properties(&self) -> &crate::PropertyRegistry {
        &self.properties
    }

    /// Returns the total number of styled nodes (matches `Document::len()`).
    #[must_use]
    pub fn len(&self) -> usize {
        self.styles.len()
    }

    /// Returns `true` if no nodes are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.styles.is_empty()
    }

    /// Returns `true` if the document stylesheet contained any `@container` rules.
    #[must_use]
    pub fn has_container_queries(&self) -> bool {
        self.container_cache.is_some()
    }

    /// Re-resolves the document's styles with measured container content-box `(width, height)`
    /// dimensions active for `@container` query evaluation.
    #[must_use]
    pub fn resolve_with_container_sizes(
        &self,
        doc: &Document,
        container_sizes: &HashMap<NodeId, (Pt, Pt)>,
    ) -> Self {
        let Some(cache) = &self.container_cache else {
            return self.clone();
        };
        let initial_page = resolve_base_page_geometry(
            &cache.sheet.page_rules,
            &cache.layer_ranks,
            self.default_page,
        );
        let eval_ctx = ContainerEvalContext {
            styles: &self.styles,
            sizes: container_sizes,
            rem: self.root_font_size,
            rlh: self.root_line_height,
            vw_100: initial_page.content_width(),
            vh_100: initial_page.content_height(),
        };
        let mut resolved = resolve_styles_inner(
            doc,
            &cache.sheet,
            self.default_page,
            Some(&eval_ctx),
            Some(cache),
        );
        resolved.container_cache = Some(Arc::clone(cache));
        resolved
    }

    /// Resolves `@page` geometry, page-context styling, pre-press `bleed`/`marks`,
    /// `counter-reset: page`, and all generated margin boxes for a physical page
    /// `(page_number, page_name, is_blank)`.
    #[must_use]
    pub fn resolve_page(
        &self,
        page_number: usize,
        page_name: Option<&str>,
        is_blank: bool,
    ) -> ResolvedPageStyle {
        let reg_opt = if self.properties.is_empty() {
            None
        } else {
            Some(&self.properties)
        };
        resolve_page_for(
            &self.page_rules,
            &self.layer_ranks,
            self.default_page,
            &self.page_base_style,
            self.page_custom_vars.as_ref(),
            reg_opt,
            self.root_font_size,
            self.root_line_height,
            page_number,
            page_name,
            is_blank,
        )
    }
}

/// Minimum DOM node count before selector matching fans out across Rayon threads.
#[cfg(feature = "parallel")]
const PARALLEL_CASCADE_THRESHOLD: usize = 256;

/// Context for evaluating `@container` rules against measured ancestor container boxes.
struct ContainerEvalContext<'a> {
    styles: &'a [Arc<ComputedStyle>],
    sizes: &'a HashMap<NodeId, (Pt, Pt)>,
    rem: Pt,
    rlh: Pt,
    vw_100: Pt,
    vh_100: Pt,
}

impl ContainerEvalContext<'_> {
    fn matches_clause(
        &self,
        doc: &Document,
        node_id: NodeId,
        clause: &crate::ContainerQueryClause,
    ) -> bool {
        let needs_block = clause.condition.requires_block_size();
        let mut cursor = doc.get(node_id).parent;
        while let Some(anc) = cursor {
            let st = self.styles[anc.index()].as_ref();
            let type_ok = match st.container_type() {
                crate::ContainerType::Normal => false,
                crate::ContainerType::InlineSize => !needs_block,
                crate::ContainerType::Size => true,
            };
            let name_ok = clause
                .name
                .as_deref()
                .is_none_or(|req| st.container_name().iter().any(|n| n == req));
            if type_ok && name_ok {
                let Some(&(w, h)) = self.sizes.get(&anc) else {
                    return false;
                };
                let em = st.font_size;
                let lh = st.resolved_line_height();
                let units = UnitContext {
                    em,
                    rem: self.rem,
                    lh,
                    rlh: self.rlh,
                    vw_100: self.vw_100,
                    vh_100: self.vh_100,
                };
                return clause.condition.evaluate(w, h, units);
            }
            cursor = doc.get(anc).parent;
        }
        false
    }

    fn matches_all(
        &self,
        doc: &Document,
        node_id: NodeId,
        clauses: &[crate::ContainerQueryClause],
    ) -> bool {
        clauses
            .iter()
            .all(|clause| self.matches_clause(doc, node_id, clause))
    }
}

/// Resolves `@page` styles and cascaded [`ComputedStyle`]s for every node in `doc`.
#[must_use]
pub fn resolve_styles(
    doc: &Document,
    author_sheet: &Stylesheet,
    default_page: PageStyle,
) -> StyleTree {
    resolve_styles_inner(doc, author_sheet, default_page, None, None)
}

#[derive(Default)]
struct NodePseudoStyles {
    before: Option<ComputedStyle>,
    after: Option<ComputedStyle>,
    first_letter: Option<ComputedStyle>,
    first_line: Option<ComputedStyle>,
    footnote_call: Option<ComputedStyle>,
    footnote_marker: Option<ComputedStyle>,
}

impl NodePseudoStyles {
    fn is_empty(&self) -> bool {
        self.before.is_none()
            && self.after.is_none()
            && self.first_letter.is_none()
            && self.first_line.is_none()
            && self.footnote_call.is_none()
            && self.footnote_marker.is_none()
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_pseudo_bucket_style(
    doc: &Document,
    node_id: NodeId,
    el: &pagedom_dom::ElementData,
    base_style: &ComputedStyle,
    units: CascadeUnits,
    parent_vars: Option<Arc<HashMap<String, String>>>,
    reg_opt: Option<&crate::PropertyRegistry>,
    registered_defaults: Option<&Arc<HashMap<String, String>>>,
    ua_sheet: &Stylesheet,
    ua_bucket: &BucketSet,
    author_sheet: &Stylesheet,
    author_bucket: &BucketSet,
    layer_ranks: &HashMap<String, usize>,
    dom_index: Option<&DomIndex>,
    container_ctx: Option<&ContainerEvalContext<'_>>,
    reset_content: bool,
) -> Option<ComputedStyle> {
    let mut decls = Vec::new();
    collect_sheet(
        doc, node_id, el, ua_sheet, ua_bucket, None, dom_index, true, None, &mut decls,
    );
    collect_sheet(
        doc,
        node_id,
        el,
        author_sheet,
        author_bucket,
        Some(layer_ranks),
        dom_index,
        false,
        container_ctx,
        &mut decls,
    );
    if decls.is_empty() {
        return None;
    }
    decls.sort_by_key(|d| d.key);
    let mut ps = inherit_from(base_style);
    ps.display = Display::Inline;
    if reset_content && let Some(paged) = ps.paged.as_deref_mut() {
        paged.content = ContentValue::Normal;
    }
    let _ = apply_declarations_with_registry(
        &mut ps,
        &decls,
        units,
        parent_vars,
        reg_opt,
        registered_defaults,
        false,
        None,
    );
    Some(ps)
}

#[allow(clippy::too_many_lines)]
fn resolve_styles_inner(
    doc: &Document,
    author_sheet: &Stylesheet,
    default_page: PageStyle,
    container_ctx: Option<&ContainerEvalContext<'_>>,
    cached: Option<&ContainerCache>,
) -> StyleTree {
    let ua = ua_stylesheet();
    let mut owned_author_index: Option<RuleIndex> = None;
    let mut owned_layer_ranks: Option<HashMap<String, usize>> = None;
    let owned_dom_index: Option<DomIndex>;

    let (author_index, layer_ranks, dom_index): (
        &RuleIndex,
        &HashMap<String, usize>,
        Option<&DomIndex>,
    ) = if let Some(cache) = cached {
        let needs_dom = ua.index.needs_dom_index || cache.author_index.needs_dom_index;
        let cached_dom = cache.dom_index.as_ref().filter(|d| d.len() == doc.len());
        if needs_dom && cached_dom.is_none() {
            owned_dom_index = Some(DomIndex::build(doc));
        } else {
            owned_dom_index = None;
        }
        (
            &cache.author_index,
            &cache.layer_ranks,
            owned_dom_index.as_ref().or(cached_dom),
        )
    } else {
        let idx_ref: &RuleIndex = owned_author_index.insert(RuleIndex::build(author_sheet));
        let ranks_ref: &HashMap<String, usize> =
            owned_layer_ranks.insert(compute_layer_ranks(&author_sheet.layers));
        owned_dom_index = if ua.index.needs_dom_index || idx_ref.needs_dom_index {
            Some(DomIndex::build(doc))
        } else {
            None
        };
        (idx_ref, ranks_ref, owned_dom_index.as_ref())
    };

    let match_node = |idx: usize| -> Option<Vec<OrderedDecl<'_>>> {
        let node_id = NodeId::from_index(idx);
        match &doc.get(node_id).data {
            NodeData::Element(el) => Some(collect_matched_declarations(
                doc,
                node_id,
                el,
                &ua.sheet,
                &ua.index,
                author_sheet,
                author_index,
                layer_ranks,
                dom_index,
                container_ctx,
            )),
            _ => None,
        }
    };

    // Match selectors for all elements (in parallel with Rayon on medium/large documents).
    #[cfg(feature = "parallel")]
    let matched_all: Vec<Option<Vec<OrderedDecl<'_>>>> = if doc.len() >= PARALLEL_CASCADE_THRESHOLD
    {
        (0..doc.len()).into_par_iter().map(match_node).collect()
    } else {
        (0..doc.len()).map(match_node).collect()
    };
    #[cfg(not(feature = "parallel"))]
    let matched_all: Vec<Option<Vec<OrderedDecl<'_>>>> = (0..doc.len()).map(match_node).collect();

    let default_root = Arc::new(ComputedStyle::default());
    let mut style_slots: Vec<Option<Arc<ComputedStyle>>> = vec![None; doc.len()];
    let mut custom_vars: Vec<Option<Arc<HashMap<String, String>>>> = vec![None; doc.len()];
    let mut root_font_size = Pt(12.0);
    let mut root_line_height = default_root.resolved_line_height();
    let mut root_vars: Option<Arc<HashMap<String, String>>> = None;

    // Pre-compute the base `@page` content area so `vw`/`vh`/`vmin`/`vmax` resolve against
    // the document's active page geometry rather than hardcoded A4 fallback dimensions.
    let initial_page =
        resolve_base_page_geometry(&author_sheet.page_rules, layer_ranks, default_page);
    let viewport_width = initial_page.content_width();
    let viewport_height = initial_page.content_height();

    let property_registry = crate::PropertyRegistry::from_rules(&author_sheet.properties);
    let reg_opt = if property_registry.is_empty() {
        None
    } else {
        Some(&property_registry)
    };
    let root_registered_defaults: Option<Arc<HashMap<String, String>>> = reg_opt.map(|reg| {
        let mut defaults = HashMap::new();
        for (name, prop) in reg.iter() {
            if let Some(ref init) = prop.initial_value {
                defaults.insert(name.clone(), init.clone());
            }
        }
        Arc::new(defaults)
    });

    let mut any_footnote = false;

    // Pre-order traversal guarantees parents are always resolved before children.
    for node_id in doc.descendants(doc.root()) {
        let parent_idx = doc.get(node_id).parent.map(NodeId::index);
        let parent_arc: &Arc<ComputedStyle> = parent_idx
            .and_then(|p| style_slots[p].as_ref())
            .unwrap_or(&default_root);
        let parent_style_ref = parent_arc.as_ref();
        let parent_font_size = parent_style_ref.font_size;
        let parent_line_height = parent_style_ref.resolved_line_height();
        let parent_vars = parent_idx.and_then(|p| custom_vars[p].clone());
        let cascade_units = CascadeUnits {
            parent_em: parent_font_size,
            parent_lh: parent_line_height,
            rem: root_font_size,
            rlh: root_line_height,
            vw_100: viewport_width,
            vh_100: viewport_height,
        };

        match &doc.get(node_id).data {
            NodeData::Element(el) => {
                let mut computed = inherit_from(parent_style_ref);
                apply_html_bidi_and_lang_hints(el, &mut computed);
                let is_root = doc.get(node_id).parent == Some(doc.root());
                let node_vars = if let Some(matched) = &matched_all[node_id.index()] {
                    apply_declarations_with_registry(
                        &mut computed,
                        matched,
                        cascade_units,
                        parent_vars,
                        reg_opt,
                        root_registered_defaults.as_ref(),
                        is_root,
                        None,
                    )
                } else if let Some(reg) = reg_opt {
                    Some(inherit_vars_with_registry(
                        parent_vars,
                        reg,
                        root_registered_defaults.as_ref(),
                    ))
                } else {
                    parent_vars
                };

                if computed.float_mode == FloatMode::Footnote {
                    any_footnote = true;
                }
                if is_root {
                    root_font_size = computed.font_size;
                    root_line_height = computed.resolved_line_height();
                    root_vars.clone_from(&node_vars);
                }
                style_slots[node_id.index()] = Some(Arc::new(computed));
                custom_vars[node_id.index()] = node_vars;
            }
            NodeData::Text(_) => {
                // Share the parent element's `Arc<ComputedStyle>` directly with zero allocation
                // whenever none of the 3 non-inherited inline-shaping properties (`unicode-bidi`,
                // `dir="auto"`, or `vertical-align: super/sub`) are set on the parent.
                let can_share_parent = parent_style_ref.unicode_bidi == UnicodeBidi::Normal
                    && !parent_style_ref.dir_auto()
                    && !matches!(
                        parent_style_ref.vertical_align,
                        crate::VerticalAlign::Super | crate::VerticalAlign::Sub
                    );
                style_slots[node_id.index()] = Some(if can_share_parent {
                    Arc::clone(parent_arc)
                } else {
                    Arc::new(inherit_from(parent_style_ref))
                });
                custom_vars[node_id.index()] = parent_vars;
            }
            _ => {
                style_slots[node_id.index()] = Some(Arc::clone(parent_arc));
                custom_vars[node_id.index()] = parent_vars;
            }
        }
    }

    let styles: Vec<Arc<ComputedStyle>> = style_slots
        .into_iter()
        .map(|s| s.unwrap_or_else(|| Arc::clone(&default_root)))
        .collect();

    let has_before = !ua.index.before.is_empty() || !author_index.before.is_empty();
    let has_after = !ua.index.after.is_empty() || !author_index.after.is_empty();
    let has_first_letter =
        !ua.index.first_letter.is_empty() || !author_index.first_letter.is_empty();
    let has_first_line = !ua.index.first_line.is_empty() || !author_index.first_line.is_empty();
    let mut before_styles: HashMap<NodeId, Arc<ComputedStyle>> = HashMap::new();
    let mut after_styles: HashMap<NodeId, Arc<ComputedStyle>> = HashMap::new();
    let mut footnote_call_styles: HashMap<NodeId, Arc<ComputedStyle>> = HashMap::new();
    let mut footnote_marker_styles: HashMap<NodeId, Arc<ComputedStyle>> = HashMap::new();
    let mut first_letter_styles: HashMap<NodeId, Arc<ComputedStyle>> = HashMap::new();
    let mut first_line_styles: HashMap<NodeId, Arc<ComputedStyle>> = HashMap::new();

    if has_before || has_after || has_first_letter || has_first_line || any_footnote {
        let compute_pseudos = |idx: usize| -> Option<(NodeId, NodePseudoStyles)> {
            let node_id = NodeId::from_index(idx);
            let NodeData::Element(el) = &doc.get(node_id).data else {
                return None;
            };
            let parent_style = styles[idx].as_ref();
            if parent_style.display == Display::None {
                return None;
            }
            let is_footnote = parent_style.float_mode == FloatMode::Footnote;
            if !has_before && !has_after && !has_first_letter && !has_first_line && !is_footnote {
                return None;
            }
            let parent_vars = custom_vars[idx].clone();
            let parent_units = CascadeUnits {
                parent_em: parent_style.font_size,
                parent_lh: parent_style.resolved_line_height(),
                rem: root_font_size,
                rlh: root_line_height,
                vw_100: viewport_width,
                vh_100: viewport_height,
            };
            let mut out = NodePseudoStyles::default();

            if has_before
                && let Some(ps) = resolve_pseudo_bucket_style(
                    doc,
                    node_id,
                    el,
                    parent_style,
                    parent_units,
                    parent_vars.clone(),
                    reg_opt,
                    root_registered_defaults.as_ref(),
                    &ua.sheet,
                    &ua.index.before,
                    author_sheet,
                    &author_index.before,
                    layer_ranks,
                    dom_index,
                    container_ctx,
                    true,
                )
                && !matches!(ps.content(), ContentValue::Normal | ContentValue::None)
                && ps.display != Display::None
            {
                out.before = Some(ps);
            }

            if has_after
                && let Some(ps) = resolve_pseudo_bucket_style(
                    doc,
                    node_id,
                    el,
                    parent_style,
                    parent_units,
                    parent_vars.clone(),
                    reg_opt,
                    root_registered_defaults.as_ref(),
                    &ua.sheet,
                    &ua.index.after,
                    author_sheet,
                    &author_index.after,
                    layer_ranks,
                    dom_index,
                    container_ctx,
                    true,
                )
                && !matches!(ps.content(), ContentValue::Normal | ContentValue::None)
                && ps.display != Display::None
            {
                out.after = Some(ps);
            }

            if has_first_letter {
                out.first_letter = resolve_pseudo_bucket_style(
                    doc,
                    node_id,
                    el,
                    parent_style,
                    parent_units,
                    parent_vars.clone(),
                    reg_opt,
                    root_registered_defaults.as_ref(),
                    &ua.sheet,
                    &ua.index.first_letter,
                    author_sheet,
                    &author_index.first_letter,
                    layer_ranks,
                    dom_index,
                    container_ctx,
                    false,
                );
            }

            if has_first_line {
                out.first_line = resolve_pseudo_bucket_style(
                    doc,
                    node_id,
                    el,
                    parent_style,
                    parent_units,
                    parent_vars.clone(),
                    reg_opt,
                    root_registered_defaults.as_ref(),
                    &ua.sheet,
                    &ua.index.first_line,
                    author_sheet,
                    &author_index.first_line,
                    layer_ranks,
                    dom_index,
                    container_ctx,
                    false,
                );
            }

            if is_footnote {
                let call_base_style = doc
                    .get(node_id)
                    .parent
                    .map_or(parent_style, |p| styles[p.index()].as_ref());
                let call_units = CascadeUnits {
                    parent_em: call_base_style.font_size,
                    parent_lh: call_base_style.resolved_line_height(),
                    rem: root_font_size,
                    rlh: root_line_height,
                    vw_100: viewport_width,
                    vh_100: viewport_height,
                };
                if let Some(ps) = resolve_pseudo_bucket_style(
                    doc,
                    node_id,
                    el,
                    call_base_style,
                    call_units,
                    parent_vars.clone(),
                    reg_opt,
                    root_registered_defaults.as_ref(),
                    &ua.sheet,
                    &ua.index.footnote_call,
                    author_sheet,
                    &author_index.footnote_call,
                    layer_ranks,
                    dom_index,
                    container_ctx,
                    true,
                ) && !matches!(ps.content(), ContentValue::None)
                    && ps.display != Display::None
                {
                    out.footnote_call = Some(ps);
                }

                if let Some(ps) = resolve_pseudo_bucket_style(
                    doc,
                    node_id,
                    el,
                    parent_style,
                    parent_units,
                    parent_vars,
                    reg_opt,
                    root_registered_defaults.as_ref(),
                    &ua.sheet,
                    &ua.index.footnote_marker,
                    author_sheet,
                    &author_index.footnote_marker,
                    layer_ranks,
                    dom_index,
                    container_ctx,
                    true,
                ) && !matches!(ps.content(), ContentValue::None)
                    && ps.display != Display::None
                {
                    out.footnote_marker = Some(ps);
                }
            }

            if out.is_empty() {
                None
            } else {
                Some((node_id, out))
            }
        };

        #[cfg(feature = "parallel")]
        let pseudo_results: Vec<(NodeId, NodePseudoStyles)> =
            if doc.len() >= PARALLEL_CASCADE_THRESHOLD {
                (0..doc.len())
                    .into_par_iter()
                    .filter_map(compute_pseudos)
                    .collect()
            } else {
                (0..doc.len()).filter_map(compute_pseudos).collect()
            };
        #[cfg(not(feature = "parallel"))]
        let pseudo_results: Vec<(NodeId, NodePseudoStyles)> =
            (0..doc.len()).filter_map(compute_pseudos).collect();

        for (node_id, ps) in pseudo_results {
            if let Some(s) = ps.before {
                before_styles.insert(node_id, Arc::new(s));
            }
            if let Some(s) = ps.after {
                after_styles.insert(node_id, Arc::new(s));
            }
            if let Some(s) = ps.first_letter {
                first_letter_styles.insert(node_id, Arc::new(s));
            }
            if let Some(s) = ps.first_line {
                first_line_styles.insert(node_id, Arc::new(s));
            }
            if let Some(s) = ps.footnote_call {
                footnote_call_styles.insert(node_id, Arc::new(s));
            }
            if let Some(s) = ps.footnote_marker {
                footnote_marker_styles.insert(node_id, Arc::new(s));
            }
        }
    }

    let (page_base_style, page_custom_vars) = if let Some(body_id) = doc.body() {
        (
            (*styles[body_id.index()]).clone(),
            custom_vars[body_id.index()].clone().or(root_vars),
        )
    } else {
        (ComputedStyle::default(), root_vars)
    };

    let (page, first_page) = resolve_page_styles(
        &author_sheet.page_rules,
        layer_ranks,
        default_page,
        page_custom_vars.as_ref(),
        reg_opt,
        root_font_size,
        root_line_height,
    );

    let layer_ranks_owned = if let Some(owned) = owned_layer_ranks {
        owned
    } else if let Some(cache) = cached {
        cache.layer_ranks.clone()
    } else {
        HashMap::new()
    };
    let container_cache = if cached.is_none()
        && container_ctx.is_none()
        && author_sheet
            .rules
            .iter()
            .any(|r| !r.container_conditions.is_empty())
    {
        Some(Arc::new(ContainerCache {
            sheet: author_sheet.clone(),
            author_index: owned_author_index.unwrap_or_else(|| RuleIndex::build(author_sheet)),
            layer_ranks: layer_ranks_owned.clone(),
            dom_index: owned_dom_index,
        }))
    } else {
        None
    };

    let counter_styles =
        crate::CounterStyleRegistry::from_rules(&author_sheet.counter_styles, &layer_ranks_owned);

    StyleTree {
        page,
        first_page,
        default_page,
        page_rules: author_sheet.page_rules.clone(),
        layer_ranks: layer_ranks_owned,
        font_faces: author_sheet.font_faces.clone(),
        counter_styles,
        properties: property_registry,
        root_font_size,
        root_line_height,
        page_base_style,
        page_custom_vars,
        styles,
        custom_vars,
        before_styles,
        after_styles,
        footnote_call_styles,
        footnote_marker_styles,
        first_letter_styles,
        first_line_styles,
        container_cache,
    }
}

fn resolve_base_page_geometry(
    page_rules: &[PageRule],
    layer_ranks: &HashMap<String, usize>,
    default_page: PageStyle,
) -> PageStyle {
    let mut matching_base: Vec<(usize, usize, &PageRule)> = page_rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| {
            rule.selectors
                .iter()
                .any(|s| s.name.is_none() && s.pseudos.is_empty())
        })
        .map(|(order, rule)| {
            let layer_rank = rule
                .layer
                .as_deref()
                .and_then(|name| layer_ranks.get(name))
                .copied()
                .unwrap_or(usize::MAX);
            (layer_rank, order, rule)
        })
        .collect();
    matching_base.sort_by_key(|&(layer_rank, order, _)| (layer_rank, order));

    let mut base = default_page;
    let mut base_bleed = PageBleed::Auto;
    let mut base_marks = PageMarks::NONE;
    let matched_slice: Vec<MatchedPageGeom<'_>> = matching_base
        .into_iter()
        .map(|(layer_rank, order, rule)| MatchedPageGeom {
            layer_rank,
            spec: (0, 0, 0),
            order,
            rule,
        })
        .collect();
    apply_page_geometry_decls(
        &matched_slice,
        &mut base,
        &mut base_bleed,
        &mut base_marks,
        None,
    );
    base
}

fn resolve_page_styles(
    page_rules: &[PageRule],
    layer_ranks: &HashMap<String, usize>,
    default_page: PageStyle,
    base_vars: Option<&Arc<HashMap<String, String>>>,
    registry: Option<&crate::PropertyRegistry>,
    root_font_size: Pt,
    root_line_height: Pt,
) -> (PageStyle, Option<PageStyle>) {
    let mut matching_base: Vec<(usize, usize, &PageRule)> = page_rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| {
            rule.selectors
                .iter()
                .any(|s| s.name.is_none() && s.pseudos.is_empty())
        })
        .map(|(order, rule)| {
            let layer_rank = rule
                .layer
                .as_deref()
                .and_then(|name| layer_ranks.get(name))
                .copied()
                .unwrap_or(usize::MAX);
            (layer_rank, order, rule)
        })
        .collect();
    matching_base.sort_by_key(|&(layer_rank, order, _)| (layer_rank, order));

    let mut base = default_page;
    let mut base_bleed = PageBleed::Auto;
    let mut base_marks = PageMarks::NONE;
    let matched_slice: Vec<MatchedPageGeom<'_>> = matching_base
        .into_iter()
        .map(|(layer_rank, order, rule)| MatchedPageGeom {
            layer_rank,
            spec: (0, 0, 0),
            order,
            rule,
        })
        .collect();
    apply_page_geometry_decls(
        &matched_slice,
        &mut base,
        &mut base_bleed,
        &mut base_marks,
        base_vars.map(Arc::as_ref),
    );

    let first_resolved = resolve_page_for(
        page_rules,
        layer_ranks,
        default_page,
        &ComputedStyle::default(),
        base_vars,
        registry,
        root_font_size,
        root_line_height,
        1,
        None,
        false,
    );
    let first_page = if first_resolved.page == base {
        None
    } else {
        Some(first_resolved.page)
    };

    (base, first_page)
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn resolve_page_for(
    page_rules: &[PageRule],
    layer_ranks: &HashMap<String, usize>,
    default_page: PageStyle,
    base_doc_style: &ComputedStyle,
    base_vars: Option<&Arc<HashMap<String, String>>>,
    registry: Option<&crate::PropertyRegistry>,
    root_font_size: Pt,
    root_line_height: Pt,
    page_number: usize,
    page_name: Option<&str>,
    is_blank: bool,
) -> ResolvedPageStyle {
    struct MatchedPageRule<'a> {
        layer_rank: usize,
        spec: (u16, u16, u16),
        order: usize,
        rule: &'a PageRule,
    }
    // Collect matching `@page` rules sorted by (layer_rank, specificity, rule_order).
    let mut matching: Vec<MatchedPageRule<'_>> = Vec::new();
    for (rule_order, rule) in page_rules.iter().enumerate() {
        let mut best_spec: Option<(u16, u16, u16)> = None;
        for selector in &rule.selectors {
            if selector.matches(page_number, page_name, is_blank) {
                let spec = selector.specificity();
                best_spec = Some(match best_spec {
                    Some(prev) => prev.max(spec),
                    None => spec,
                });
            }
        }
        if let Some(spec) = best_spec {
            let layer_rank = rule
                .layer
                .as_deref()
                .and_then(|name| layer_ranks.get(name))
                .copied()
                .unwrap_or(usize::MAX);
            matching.push(MatchedPageRule {
                layer_rank,
                spec,
                order: rule_order,
                rule,
            });
        }
    }
    matching.sort_by_key(|m| (m.layer_rank, m.spec, m.order));

    let mut page = default_page;
    let mut bleed = PageBleed::Auto;
    let mut marks = PageMarks::NONE;
    let mut page_ordered_decls: Vec<OrderedDecl<'_>> = Vec::new();
    for m in &matching {
        let (layer_rank, spec, rule_order, rule) = (m.layer_rank, m.spec, m.order, m.rule);
        let mapped_spec = Specificity(spec.0, spec.1, spec.2);
        for (decl_order, decl) in rule.declarations.iter().enumerate() {
            let (origin, layer_priority) = author_origin_and_layer(
                decl.important,
                (layer_rank != usize::MAX).then_some(layer_rank),
            );
            page_ordered_decls.push(OrderedDecl {
                key: CascadeKey {
                    origin,
                    layer_priority,
                    specificity: mapped_spec,
                    rule_order: (rule_order, 0),
                    decl_order,
                },
                property: OwnedOrRef::Ref(&decl.property),
            });
        }
    }
    page_ordered_decls.sort_by_key(|d| d.key);

    let mut page_ctx_style = inherit_from(base_doc_style);
    let initial_page_units = CascadeUnits {
        parent_em: base_doc_style.font_size,
        parent_lh: base_doc_style.resolved_line_height(),
        rem: root_font_size,
        rlh: root_line_height,
        vw_100: page.content_width(),
        vh_100: page.content_height(),
    };
    let page_vars = apply_declarations_with_registry(
        &mut page_ctx_style,
        &page_ordered_decls,
        initial_page_units,
        base_vars.cloned(),
        registry,
        None,
        false,
        None,
    );
    // Apply `@page` geometry descriptors (literal and deferred `var()`) in full cascade
    // order (origin/!important, layer, specificity, rule order, declaration order).
    let matched_geom: Vec<MatchedPageGeom<'_>> = matching
        .iter()
        .map(|m| MatchedPageGeom {
            layer_rank: m.layer_rank,
            spec: m.spec,
            order: m.order,
            rule: m.rule,
        })
        .collect();
    apply_page_geometry_decls(
        &matched_geom,
        &mut page,
        &mut bleed,
        &mut marks,
        page_vars.as_deref(),
    );
    // Re-resolve `@page` style declarations against the resolved `@page` viewport dimensions
    // so `vw`/`vh`/`vmin`/`vmax` see the final `size:` and `margin:` values.
    let page_units = CascadeUnits {
        parent_em: base_doc_style.font_size,
        parent_lh: base_doc_style.resolved_line_height(),
        rem: root_font_size,
        rlh: root_line_height,
        vw_100: page.content_width(),
        vh_100: page.content_height(),
    };
    if page.content_width() != initial_page_units.vw_100
        || page.content_height() != initial_page_units.vh_100
    {
        page_ctx_style = inherit_from(base_doc_style);
        let _ = apply_declarations_with_registry(
            &mut page_ctx_style,
            &page_ordered_decls,
            page_units,
            base_vars.cloned(),
            registry,
            None,
            false,
            None,
        );
    }

    let page_counter_reset = page_ctx_style
        .counter_reset()
        .iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case("page"))
        .map(|(_, val)| *val);

    let footnote_counter_reset = page_ctx_style
        .counter_reset()
        .iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case("footnote"))
        .map(|(_, val)| *val);

    // Resolve `@footnote` area style (with print-sane defaults overridable by `@page { @footnote { ... } }`).
    let mut footnote_area = inherit_from(&page_ctx_style);
    footnote_area.margin.top = Pt(8.0);
    footnote_area.padding.top = Pt(4.0);
    footnote_area.borders.top = BorderSide {
        width: Pt(0.5),
        style: BorderStyle::Solid,
        color: Color::rgb(107, 114, 128),
    };
    footnote_area.font_size = Pt((page_ctx_style.font_size.raw() * 0.85).max(8.0));
    let mut fn_decls: Vec<OrderedDecl<'_>> = Vec::new();
    for m in &matching {
        let (layer_rank, spec, rule_order, rule) = (m.layer_rank, m.spec, m.order, m.rule);
        let mapped_spec = Specificity(spec.0, spec.1, spec.2);
        for (decl_order, decl) in rule.footnote_area.iter().enumerate() {
            let (origin, layer_priority) = author_origin_and_layer(
                decl.important,
                (layer_rank != usize::MAX).then_some(layer_rank),
            );
            fn_decls.push(OrderedDecl {
                key: CascadeKey {
                    origin,
                    layer_priority,
                    specificity: mapped_spec,
                    rule_order: (rule_order, 0),
                    decl_order,
                },
                property: OwnedOrRef::Ref(&decl.property),
            });
        }
    }
    if !fn_decls.is_empty() {
        fn_decls.sort_by_key(|d| d.key);
        let default_border = footnote_area.borders.top;
        let fn_units = CascadeUnits {
            parent_em: page_ctx_style.font_size,
            parent_lh: page_ctx_style.resolved_line_height(),
            rem: root_font_size,
            rlh: root_line_height,
            vw_100: page.content_width(),
            vh_100: page.content_height(),
        };
        let _ = apply_declarations_with_registry(
            &mut footnote_area,
            &fn_decls,
            fn_units,
            page_vars.clone(),
            registry,
            None,
            false,
            Some(default_border),
        );
    }

    // Resolve each of the 16 margin boxes that has at least one matching rule.
    let mut margin_boxes = Vec::new();
    for kind in MarginBoxKind::ALL {
        let mut box_decls: Vec<OrderedDecl<'_>> = Vec::new();
        for m in &matching {
            let (layer_rank, spec, rule_order, rule) = (m.layer_rank, m.spec, m.order, m.rule);
            let mapped_spec = Specificity(spec.0, spec.1, spec.2);
            for (mb_idx, mb_rule) in rule.margin_boxes.iter().enumerate() {
                if mb_rule.kind != kind {
                    continue;
                }
                for (decl_order, decl) in mb_rule.declarations.iter().enumerate() {
                    let (origin, layer_priority) = author_origin_and_layer(
                        decl.important,
                        (layer_rank != usize::MAX).then_some(layer_rank),
                    );
                    box_decls.push(OrderedDecl {
                        key: CascadeKey {
                            origin,
                            layer_priority,
                            specificity: mapped_spec,
                            rule_order: (rule_order, mb_idx),
                            decl_order,
                        },
                        property: OwnedOrRef::Ref(&decl.property),
                    });
                }
            }
        }
        if box_decls.is_empty() {
            continue;
        }
        box_decls.sort_by_key(|d| d.key);

        let mut mb_style = inherit_from(&page_ctx_style);
        mb_style.text_align = kind.default_text_align();
        mb_style.vertical_align = kind.default_vertical_align();
        if let Some(paged) = mb_style.paged.as_deref_mut() {
            paged.content = ContentValue::Normal;
        }
        let mb_units = CascadeUnits {
            parent_em: page_ctx_style.font_size,
            parent_lh: page_ctx_style.resolved_line_height(),
            rem: root_font_size,
            rlh: root_line_height,
            vw_100: page.content_width(),
            vh_100: page.content_height(),
        };
        let _ = apply_declarations_with_registry(
            &mut mb_style,
            &box_decls,
            mb_units,
            page_vars.clone(),
            registry,
            None,
            false,
            None,
        );

        // Per CSS Paged Media §4.2, a margin box is generated iff `content` is neither `normal` nor `none`.
        if !matches!(
            mb_style.content(),
            ContentValue::Normal | ContentValue::None
        ) {
            margin_boxes.push(MarginBoxStyle {
                kind,
                style: mb_style,
            });
        }
    }

    ResolvedPageStyle {
        page,
        background_color: page_ctx_style.background_color,
        cmyk_background_color: page_ctx_style.cmyk_background_color(),
        bleed,
        marks,
        page_counter_reset,
        footnote_counter_reset,
        margin_boxes,
        footnote_area,
    }
}

struct MatchedPageGeom<'a> {
    layer_rank: usize,
    spec: (u16, u16, u16),
    order: usize,
    rule: &'a PageRule,
}

fn apply_page_geometry_decls(
    matching: &[MatchedPageGeom<'_>],
    page: &mut PageStyle,
    bleed: &mut PageBleed,
    marks: &mut PageMarks,
    vars: Option<&HashMap<String, String>>,
) {
    let mut ordered: Vec<(CascadeKey, &PageGeometryValue)> = Vec::new();
    for m in matching {
        let (layer_rank, spec, rule_order, rule) = (m.layer_rank, m.spec, m.order, m.rule);
        let mapped_spec = Specificity(spec.0, spec.1, spec.2);
        for (decl_order, decl) in rule.geometry_decls.iter().enumerate() {
            let (origin, layer_priority) = author_origin_and_layer(
                decl.important,
                (layer_rank != usize::MAX).then_some(layer_rank),
            );
            ordered.push((
                CascadeKey {
                    origin,
                    layer_priority,
                    specificity: mapped_spec,
                    rule_order: (rule_order, 0),
                    decl_order,
                },
                &decl.value,
            ));
        }
    }
    ordered.sort_by_key(|(key, _)| *key);
    for (_, value) in ordered {
        match value {
            PageGeometryValue::Size(sz) => page.size = *sz,
            PageGeometryValue::Margin(b) => {
                if let Some(v) = b.top.resolve_absolute() {
                    page.margin.top = v;
                }
                if let Some(v) = b.right.resolve_absolute() {
                    page.margin.right = v;
                }
                if let Some(v) = b.bottom.resolve_absolute() {
                    page.margin.bottom = v;
                }
                if let Some(v) = b.left.resolve_absolute() {
                    page.margin.left = v;
                }
            }
            PageGeometryValue::MarginTop(len) => {
                if let Some(v) = len.resolve_absolute() {
                    page.margin.top = v;
                }
            }
            PageGeometryValue::MarginRight(len) => {
                if let Some(v) = len.resolve_absolute() {
                    page.margin.right = v;
                }
            }
            PageGeometryValue::MarginBottom(len) => {
                if let Some(v) = len.resolve_absolute() {
                    page.margin.bottom = v;
                }
            }
            PageGeometryValue::MarginLeft(len) => {
                if let Some(v) = len.resolve_absolute() {
                    page.margin.left = v;
                }
            }
            PageGeometryValue::Bleed(raw_b) => {
                *bleed = match raw_b {
                    RawPageBleed::Auto => PageBleed::Auto,
                    RawPageBleed::Length(len) => {
                        len.resolve_absolute().map_or(*bleed, PageBleed::Length)
                    }
                };
            }
            PageGeometryValue::Marks(m) => *marks = *m,
            PageGeometryValue::DeferredVar { name, raw_value } => {
                if let Some(vars) = vars
                    && let Some(expanded) = substitute_vars(raw_value, vars)
                {
                    apply_page_deferred_var_entry(page, bleed, marks, name, &expanded);
                }
            }
        }
    }
}

fn apply_page_deferred_var_entry(
    page: &mut PageStyle,
    bleed: &mut PageBleed,
    marks: &mut PageMarks,
    name: &str,
    expanded: &str,
) {
    let mut input = ParserInput::new(expanded);
    let mut parser = Parser::new(&mut input);
    if name == "size" {
        if let Ok(sz) = parse_page_size(&mut parser) {
            parser.skip_whitespace();
            if parser.is_exhausted() {
                page.size = sz;
            }
        }
    } else if name == "bleed" {
        if let Ok(raw_b) = parse_page_bleed(&mut parser) {
            parser.skip_whitespace();
            if parser.is_exhausted() {
                *bleed = match raw_b {
                    RawPageBleed::Auto => PageBleed::Auto,
                    RawPageBleed::Length(len) => {
                        len.resolve_absolute().map_or(*bleed, PageBleed::Length)
                    }
                };
            }
        }
    } else if name == "marks" {
        if let Ok(m) = parse_page_marks(&mut parser) {
            parser.skip_whitespace();
            if parser.is_exhausted() {
                *marks = m;
            }
        }
    } else if name == "margin" {
        if let Ok(b) = parse_box_shorthand(&mut parser, false) {
            parser.skip_whitespace();
            if parser.is_exhausted() {
                if let Some(v) = b.top.resolve_absolute() {
                    page.margin.top = v;
                }
                if let Some(v) = b.right.resolve_absolute() {
                    page.margin.right = v;
                }
                if let Some(v) = b.bottom.resolve_absolute() {
                    page.margin.bottom = v;
                }
                if let Some(v) = b.left.resolve_absolute() {
                    page.margin.left = v;
                }
            }
        }
    } else if let Ok(len) = parse_length(&mut parser) {
        parser.skip_whitespace();
        if parser.is_exhausted()
            && let Some(v) = len.resolve_absolute()
        {
            match name {
                "margin-top" => page.margin.top = v,
                "margin-right" => page.margin.right = v,
                "margin-bottom" => page.margin.bottom = v,
                "margin-left" => page.margin.left = v,
                _ => {}
            }
        }
    }
}

fn apply_html_bidi_and_lang_hints(el: &pagedom_dom::ElementData, computed: &mut ComputedStyle) {
    if let Some(lang) = el
        .attr("lang")
        .or_else(|| el.attr("xml:lang"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && computed.lang() != Some(lang)
    {
        computed.inherited_rare_mut().lang = Some(Arc::from(lang));
    }

    let is_isolate_tag = el.tag.eq_ignore_ascii_case("bdi");
    let is_override_tag = el.tag.eq_ignore_ascii_case("bdo");

    if is_isolate_tag {
        computed.unicode_bidi = UnicodeBidi::Isolate;
        computed.set_dir_auto(true);
    } else if is_override_tag {
        computed.unicode_bidi = UnicodeBidi::BidiOverride;
    }

    if let Some(dir) = el.attr("dir").map(str::trim) {
        if dir.eq_ignore_ascii_case("rtl") {
            computed.direction = Direction::Rtl;
            computed.set_dir_auto(false);
            if !is_override_tag {
                computed.unicode_bidi = UnicodeBidi::Isolate;
            }
        } else if dir.eq_ignore_ascii_case("ltr") {
            computed.direction = Direction::Ltr;
            computed.set_dir_auto(false);
            if !is_override_tag {
                computed.unicode_bidi = UnicodeBidi::Isolate;
            }
        } else if dir.eq_ignore_ascii_case("auto") {
            computed.set_dir_auto(true);
            if !is_override_tag {
                computed.unicode_bidi = UnicodeBidi::Isolate;
            }
        }
    }
}

/// Creates a fresh [`ComputedStyle`] copying inherited properties from `parent`
/// and resetting non-inherited properties to their CSS initial values.
///
/// Rare / heap-allocating inherited properties live behind `inherited_rare: Option<Arc<...>>`,
/// so inheritance performs at most two atomic refcount bumps (`font_family` + `inherited_rare`)
/// with zero heap allocations.
fn inherit_from(parent: &ComputedStyle) -> ComputedStyle {
    ComputedStyle {
        color: parent.color,
        color_scheme: parent.color_scheme,
        visibility: parent.visibility,
        font_family: Arc::clone(&parent.font_family),
        font_size: parent.font_size,
        font_weight: parent.font_weight,
        font_style: parent.font_style,
        line_height: parent.line_height,
        letter_spacing: parent.letter_spacing,
        word_spacing: parent.word_spacing,
        font_variant_numeric: parent.font_variant_numeric,
        hyphens: parent.hyphens,
        direction: parent.direction,
        text_align: parent.text_align,
        text_align_last: parent.text_align_last,
        text_transform: parent.text_transform,
        white_space: parent.white_space,
        text_wrap_mode: parent.text_wrap_mode,
        text_wrap_style: parent.text_wrap_style,
        overflow_wrap: parent.overflow_wrap,
        word_break: parent.word_break,
        list_style_position: parent.list_style_position,
        border_collapse: parent.border_collapse,
        border_spacing: parent.border_spacing,
        caption_side: parent.caption_side,
        empty_cells: parent.empty_cells,
        orphans: parent.orphans,
        widows: parent.widows,
        inherited_rare: parent.inherited_rare.as_ref().map(Arc::clone),
        ..ComputedStyle::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CascadeOrigin {
    UaNormal = 0,
    AuthorNormal = 1,
    InlineNormal = 2,
    AuthorImportant = 3,
    InlineImportant = 4,
    UaImportant = 5,
}

/// Computes `(CascadeOrigin, layer_priority)` for an author declaration per CSS Cascade Level 5:
/// - Normal: earlier layers (`0, 1, ...`) lose to later layers, and unlayered (`usize::MAX`) wins.
/// - `!important`: unlayered (`0`) loses to layered, and earlier layers (`usize::MAX - rank`) win.
const fn author_origin_and_layer(
    important: bool,
    layer_rank: Option<usize>,
) -> (CascadeOrigin, usize) {
    match (important, layer_rank) {
        (false, Some(rank)) => (CascadeOrigin::AuthorNormal, rank),
        (false, None) => (CascadeOrigin::AuthorNormal, usize::MAX),
        (true, Some(rank)) => (CascadeOrigin::AuthorImportant, usize::MAX - rank),
        (true, None) => (CascadeOrigin::AuthorImportant, 0),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CascadeKey {
    origin: CascadeOrigin,
    layer_priority: usize,
    specificity: Specificity,
    rule_order: (usize, usize),
    decl_order: usize,
}

struct MatchedDeclaration<'a> {
    key: CascadeKey,
    property: &'a Property,
}

enum OwnedOrRef<'a> {
    Ref(&'a Property),
    Owned(Box<Property>),
}

impl OwnedOrRef<'_> {
    fn as_ref(&self) -> &Property {
        match self {
            Self::Ref(p) => p,
            Self::Owned(p) => p,
        }
    }
}

struct OrderedDecl<'a> {
    key: CascadeKey,
    property: OwnedOrRef<'a>,
}

#[allow(clippy::too_many_arguments)]
fn collect_matched_declarations<'a>(
    doc: &Document,
    node_id: NodeId,
    el: &pagedom_dom::ElementData,
    ua_sheet: &'a Stylesheet,
    ua_index: &RuleIndex,
    author_sheet: &'a Stylesheet,
    author_index: &RuleIndex,
    layer_ranks: &HashMap<String, usize>,
    dom_index: Option<&DomIndex>,
    container_ctx: Option<&ContainerEvalContext<'_>>,
) -> Vec<OrderedDecl<'a>> {
    let mut matched: Vec<OrderedDecl<'a>> = Vec::new();

    collect_sheet(
        doc,
        node_id,
        el,
        ua_sheet,
        &ua_index.normal,
        None,
        dom_index,
        true,
        None,
        &mut matched,
    );
    collect_sheet(
        doc,
        node_id,
        el,
        author_sheet,
        &author_index.normal,
        Some(layer_ranks),
        dom_index,
        false,
        container_ctx,
        &mut matched,
    );

    if let Some(inline_css) = el.inline_style() {
        let inline_decls: Vec<Declaration> = parse_inline_declarations(inline_css);
        for (decl_order, decl) in inline_decls.into_iter().enumerate() {
            let origin = if decl.important {
                CascadeOrigin::InlineImportant
            } else {
                CascadeOrigin::InlineNormal
            };
            matched.push(OrderedDecl {
                key: CascadeKey {
                    origin,
                    layer_priority: 0,
                    specificity: Specificity::INLINE,
                    rule_order: (usize::MAX, 0),
                    decl_order,
                },
                property: OwnedOrRef::Owned(Box::new(decl.property)),
            });
        }
    }

    matched.sort_by_key(|d| d.key);
    matched
}

#[allow(clippy::too_many_arguments)]
fn collect_sheet<'a>(
    doc: &Document,
    node_id: NodeId,
    el: &pagedom_dom::ElementData,
    sheet: &'a Stylesheet,
    index: &BucketSet,
    layer_ranks: Option<&HashMap<String, usize>>,
    dom_index: Option<&DomIndex>,
    is_ua: bool,
    container_ctx: Option<&ContainerEvalContext<'_>>,
    out: &mut Vec<OrderedDecl<'a>>,
) {
    let mut matched_rules: Vec<(usize, Specificity)> = Vec::new();

    let mut test_bucket = |bucket: &[(usize, usize)]| {
        for &(rule_order, sel_idx) in bucket {
            let rule = &sheet.rules[rule_order];
            if !rule.container_conditions.is_empty() {
                let Some(ctx) = container_ctx else {
                    continue;
                };
                if !ctx.matches_all(doc, node_id, &rule.container_conditions) {
                    continue;
                }
            }
            let selector = &rule.selectors[sel_idx];
            if selector.matches_opt_index(doc, node_id, dom_index) {
                matched_rules.push((rule_order, selector.specificity));
            }
        }
    };

    if !index.universal.is_empty() {
        test_bucket(&index.universal);
    }
    if !index.by_tag.is_empty() {
        let tag_candidates = if el.tag.bytes().all(|b| !b.is_ascii_uppercase()) {
            index.by_tag.get(el.tag.as_str())
        } else {
            index.by_tag.get(&el.tag.to_ascii_lowercase())
        };
        if let Some(bucket) = tag_candidates {
            test_bucket(bucket);
        }
    }
    if !index.by_id.is_empty()
        && let Some(id) = el.id()
        && let Some(bucket) = index.by_id.get(id)
    {
        test_bucket(bucket);
    }
    if !index.by_class.is_empty() {
        for cls in el.classes() {
            if let Some(bucket) = index.by_class.get(cls) {
                test_bucket(bucket);
            }
        }
    }

    if matched_rules.len() > 1 {
        // Group equal `rule_order`s with highest specificity first so we emit each rule once.
        matched_rules.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    }

    let mut prev_rule_order: Option<usize> = None;
    for (rule_order, specificity) in matched_rules {
        if prev_rule_order == Some(rule_order) {
            continue;
        }
        prev_rule_order = Some(rule_order);
        let rule = &sheet.rules[rule_order];
        let layer_rank = layer_ranks.and_then(|ranks| {
            rule.layer
                .as_deref()
                .and_then(|name| ranks.get(name))
                .copied()
        });
        for (decl_order, decl) in rule.declarations.iter().enumerate() {
            let (origin, layer_priority) = if is_ua {
                let o = if decl.important {
                    CascadeOrigin::UaImportant
                } else {
                    CascadeOrigin::UaNormal
                };
                (o, 0)
            } else {
                author_origin_and_layer(decl.important, layer_rank)
            };
            let entry = MatchedDeclaration {
                key: CascadeKey {
                    origin,
                    layer_priority,
                    specificity,
                    rule_order: (rule_order, 0),
                    decl_order,
                },
                property: &decl.property,
            };
            out.push(OrderedDecl {
                key: entry.key,
                property: OwnedOrRef::Ref(entry.property),
            });
        }
    }
}

#[derive(Clone, Copy)]
struct CascadeUnits {
    parent_em: Pt,
    parent_lh: Pt,
    rem: Pt,
    rlh: Pt,
    vw_100: Pt,
    vh_100: Pt,
}

#[derive(Default)]
struct PendingSideRule {
    width: Option<Length>,
    style: Option<BorderStyle>,
    color: Option<ColorValue>,
}

impl PendingSideRule {
    fn set(&mut self, sh: &BorderShorthand) {
        self.width = Some(sh.width.clone());
        self.style = Some(sh.style);
        self.color = Some(sh.color.clone());
    }

    fn resolve(
        self,
        current_color: Color,
        current_cmyk: Option<CmykColor>,
        scheme: crate::ColorScheme,
        ctx: UnitContext,
    ) -> (BorderSide, Option<CmykColor>) {
        let style = self.style.unwrap_or(BorderStyle::None);
        let width = match style {
            BorderStyle::None | BorderStyle::Hidden => Pt::ZERO,
            _ => self.width.map_or(Pt::from_px(3.0), |len| {
                len.resolve_with_context(ctx, ctx.em)
            }),
        };
        let (color, cmyk) = self
            .color
            .unwrap_or(ColorValue::CurrentColor)
            .resolve_with_scheme(current_color, current_cmyk, scheme);
        (
            BorderSide {
                width,
                style,
                color,
            },
            cmyk,
        )
    }
}

#[derive(Default)]
struct PendingBorders {
    top_width: Option<Length>,
    right_width: Option<Length>,
    bottom_width: Option<Length>,
    left_width: Option<Length>,
    top_style: Option<BorderStyle>,
    right_style: Option<BorderStyle>,
    bottom_style: Option<BorderStyle>,
    left_style: Option<BorderStyle>,
    top_color: Option<ColorValue>,
    right_color: Option<ColorValue>,
    bottom_color: Option<ColorValue>,
    left_color: Option<ColorValue>,
}

impl PendingBorders {
    fn set_side(&mut self, side: BorderSideSlot, sh: &BorderShorthand) {
        match side {
            BorderSideSlot::Top => {
                self.top_width = Some(sh.width.clone());
                self.top_style = Some(sh.style);
                self.top_color = Some(sh.color.clone());
            }
            BorderSideSlot::Right => {
                self.right_width = Some(sh.width.clone());
                self.right_style = Some(sh.style);
                self.right_color = Some(sh.color.clone());
            }
            BorderSideSlot::Bottom => {
                self.bottom_width = Some(sh.width.clone());
                self.bottom_style = Some(sh.style);
                self.bottom_color = Some(sh.color.clone());
            }
            BorderSideSlot::Left => {
                self.left_width = Some(sh.width.clone());
                self.left_style = Some(sh.style);
                self.left_color = Some(sh.color.clone());
            }
        }
    }

    fn resolve(
        self,
        current_color: Color,
        current_cmyk: Option<CmykColor>,
        scheme: crate::ColorScheme,
        ctx: UnitContext,
    ) -> (Borders, BorderCmykColors) {
        let resolve_side = |w: Option<Length>, s: Option<BorderStyle>, c: Option<ColorValue>| {
            let style = s.unwrap_or(BorderStyle::None);
            let width = match style {
                BorderStyle::None | BorderStyle::Hidden => Pt::ZERO,
                _ => w.map_or(Pt::from_px(3.0), |len| {
                    len.resolve_with_context(ctx, ctx.em)
                }),
            };
            let (color, cmyk) = c.unwrap_or(ColorValue::CurrentColor).resolve_with_scheme(
                current_color,
                current_cmyk,
                scheme,
            );
            (
                BorderSide {
                    width,
                    style,
                    color,
                },
                cmyk,
            )
        };

        let (top, top_cmyk) = resolve_side(self.top_width, self.top_style, self.top_color);
        let (right, right_cmyk) =
            resolve_side(self.right_width, self.right_style, self.right_color);
        let (bottom, bottom_cmyk) =
            resolve_side(self.bottom_width, self.bottom_style, self.bottom_color);
        let (left, left_cmyk) = resolve_side(self.left_width, self.left_style, self.left_color);

        (
            Borders {
                top,
                right,
                bottom,
                left,
            },
            BorderCmykColors {
                top: top_cmyk,
                right: right_cmyk,
                bottom: bottom_cmyk,
                left: left_cmyk,
            },
        )
    }
}

#[derive(Clone, Copy)]
enum BorderSideSlot {
    Top,
    Right,
    Bottom,
    Left,
}

fn inherit_vars_with_registry(
    parent_vars: Option<Arc<HashMap<String, String>>>,
    registry: &crate::PropertyRegistry,
    defaults: Option<&Arc<HashMap<String, String>>>,
) -> Arc<HashMap<String, String>> {
    let Some(parent) = parent_vars else {
        if let Some(d) = defaults {
            return Arc::clone(d);
        }
        let mut map = HashMap::new();
        for (name, reg) in registry.iter() {
            if let Some(ref init) = reg.initial_value {
                map.insert(name.clone(), init.clone());
            }
        }
        return Arc::new(map);
    };
    if defaults.is_some_and(|d| Arc::ptr_eq(&parent, d)) {
        return parent;
    }
    let mut needs_change = false;
    for (name, reg) in registry.iter() {
        if !reg.inherits && parent.get(name).map(String::as_str) != reg.initial_value.as_deref() {
            needs_change = true;
            break;
        }
        if reg.inherits && !parent.contains_key(name) && reg.initial_value.is_some() {
            needs_change = true;
            break;
        }
    }
    if !needs_change {
        return parent;
    }
    let mut map = (*parent).clone();
    for (name, reg) in registry.iter() {
        if !reg.inherits {
            if let Some(ref init) = reg.initial_value {
                map.insert(name.clone(), init.clone());
            } else {
                map.remove(name);
            }
        } else if !map.contains_key(name)
            && let Some(ref init) = reg.initial_value
        {
            map.insert(name.clone(), init.clone());
        }
    }
    Arc::new(map)
}

/// Resolves a registered custom property on an element via memoized DFS with cycle detection,
/// returning `Some(cycle_root)` when `name` participates in a reference cycle starting at `cycle_root`.
#[allow(clippy::too_many_arguments)]
fn resolve_registered_var<'a>(
    name: &'a str,
    reg: &crate::PropertyRegistry,
    parent_vars: Option<&HashMap<String, String>>,
    authored_registered: &std::collections::BTreeMap<&'a str, &'a str>,
    resolved_map: &mut HashMap<String, String>,
    resolved_reg: &mut std::collections::BTreeMap<&'a str, Option<String>>,
    visiting: &mut Vec<&'a str>,
) -> Option<&'a str> {
    if resolved_reg.contains_key(name) {
        return None;
    }
    let prop = reg.get(name)?;
    let &raw_value = authored_registered.get(name)?;

    let parent_val = parent_vars.and_then(|p| p.get(name)).cloned();
    let fallback = || {
        if prop.inherits {
            parent_val.clone().or_else(|| prop.initial_value.clone())
        } else {
            prop.initial_value.clone()
        }
    };

    visiting.push(name);

    let trimmed = raw_value.trim();
    let (result, cycle_root) = if trimmed.eq_ignore_ascii_case("initial") {
        (prop.initial_value.clone(), None)
    } else if trimmed.eq_ignore_ascii_case("inherit") {
        (parent_val.or_else(|| prop.initial_value.clone()), None)
    } else if trimmed.eq_ignore_ascii_case("unset") || trimmed.eq_ignore_ascii_case("revert") {
        (fallback(), None)
    } else {
        // Collect all registered custom properties transitively referenced by `raw_value`
        // (including through unregistered custom properties in `resolved_map`).
        let mut pending_refs = Vec::new();
        crate::vars::collect_var_refs(raw_value, &mut pending_refs);
        let mut seen_unreg = std::collections::HashSet::new();
        let mut reg_deps: Vec<&'a str> = Vec::new();
        let mut idx = 0;
        while idx < pending_refs.len() && idx < 128 {
            let dep = pending_refs[idx].clone();
            idx += 1;
            if let Some((&reg_key, _)) = authored_registered.get_key_value(dep.as_str()) {
                if !reg_deps.contains(&reg_key) {
                    reg_deps.push(reg_key);
                }
            } else if seen_unreg.insert(dep.clone())
                && let Some(unreg_val) = resolved_map.get(&dep)
            {
                crate::vars::collect_var_refs(unreg_val, &mut pending_refs);
            }
        }

        let mut active_cycle: Option<&'a str> = None;
        for dep in reg_deps {
            if visiting.contains(&dep) {
                active_cycle = Some(dep);
                break;
            }
            if let Some(root) = resolve_registered_var(
                dep,
                reg,
                parent_vars,
                authored_registered,
                resolved_map,
                resolved_reg,
                visiting,
            ) {
                active_cycle = Some(root);
                break;
            }
        }

        if let Some(root) = active_cycle {
            let propagate = if root == name { None } else { Some(root) };
            (fallback(), propagate)
        } else {
            let prev = resolved_map.remove(name);
            let substituted = substitute_vars(raw_value, resolved_map);
            let val = match substituted {
                Some(ref val) if prop.syntax.matches_value(val) => Some(val.clone()),
                _ => {
                    let _ = prev;
                    fallback()
                }
            };
            (val, None)
        }
    };

    visiting.pop();
    if let Some(ref v) = result {
        resolved_map.insert(name.to_string(), v.clone());
    } else {
        resolved_map.remove(name);
    }
    resolved_reg.insert(name, result);
    cycle_root
}

fn is_top_border_override(prop: &Property) -> bool {
    matches!(
        prop,
        Property::Border(_)
            | Property::BorderTop(_)
            | Property::BorderStyle(_)
            | Property::BorderTopStyle(_)
            | Property::BorderWidth(_)
            | Property::BorderTopWidth(_)
            | Property::BorderColor(_)
            | Property::BorderTopColor(_)
            | Property::BorderBlock(_)
            | Property::BorderBlockStart(_)
            | Property::BorderBlockWidth(_)
            | Property::BorderBlockStartWidth(_)
            | Property::BorderBlockStyle(_)
            | Property::BorderBlockStartStyle(_)
            | Property::BorderBlockColor(_)
            | Property::BorderBlockStartColor(_)
    )
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn apply_declarations_with_registry(
    computed: &mut ComputedStyle,
    decls: &[OrderedDecl<'_>],
    units: CascadeUnits,
    parent_vars: Option<Arc<HashMap<String, String>>>,
    registry: Option<&crate::PropertyRegistry>,
    registered_defaults: Option<&Arc<HashMap<String, String>>>,
    is_root: bool,
    preserve_default_top_border: Option<BorderSide>,
) -> Option<Arc<HashMap<String, String>>> {
    // Pass 0 (fast-path skipped when no custom properties, `var()`, or `@property` exist):
    // scan for custom properties, `DeferredVar`, and Pass 1a/1b presence flags.
    let mut has_custom = false;
    let mut has_deferred = false;
    let mut has_font_scheme_dir = false;
    let mut has_color = false;
    let mut has_line_height = false;
    for entry in decls {
        match entry.property.as_ref() {
            Property::Custom { .. } => has_custom = true,
            Property::DeferredVar { .. } => has_deferred = true,
            Property::FontSize(_) | Property::ColorScheme(_) | Property::Direction(_) => {
                has_font_scheme_dir = true;
            }
            Property::Color(_) => has_color = true,
            Property::LineHeight(_) => has_line_height = true,
            _ => {}
        }
    }

    let node_vars: Option<Arc<HashMap<String, String>>> = if let Some(reg) = registry {
        if has_custom {
            let mut map = parent_vars.as_deref().cloned().unwrap_or_default();
            // Reset non-inheriting registered properties and seed missing initial values.
            for (name, prop) in reg.iter() {
                if !prop.inherits {
                    if let Some(ref init) = prop.initial_value {
                        map.insert(name.clone(), init.clone());
                    } else {
                        map.remove(name);
                    }
                } else if !map.contains_key(name)
                    && let Some(ref init) = prop.initial_value
                {
                    map.insert(name.clone(), init.clone());
                }
            }
            // Seed unregistered authored custom properties first so registered properties
            // can reference them via `var(...)`.
            for entry in decls {
                if let Property::Custom { name, value } = entry.property.as_ref()
                    && reg.get(name).is_none()
                {
                    map.insert(name.clone(), value.clone());
                }
            }
            // Apply registered custom properties with CSS-wide keywords, `var()` substitution,
            // and syntax validation.
            // Collect winning raw authored values for registered custom properties (last declaration wins).
            let mut authored_registered: std::collections::BTreeMap<&str, &str> =
                std::collections::BTreeMap::new();
            for entry in decls {
                if let Property::Custom { name, value } = entry.property.as_ref()
                    && reg.get(name).is_some()
                {
                    authored_registered.insert(name.as_str(), value.as_str());
                }
            }
            let mut resolved_reg: std::collections::BTreeMap<&str, Option<String>> =
                std::collections::BTreeMap::new();
            let mut visiting: Vec<&str> = Vec::new();
            for &name in authored_registered.keys() {
                let _ = resolve_registered_var(
                    name,
                    reg,
                    parent_vars.as_deref(),
                    &authored_registered,
                    &mut map,
                    &mut resolved_reg,
                    &mut visiting,
                );
            }
            Some(Arc::new(map))
        } else {
            Some(inherit_vars_with_registry(
                parent_vars,
                reg,
                registered_defaults,
            ))
        }
    } else if has_custom {
        let mut map = parent_vars.map_or_else(HashMap::new, |p| (*p).clone());
        for entry in decls {
            if let Property::Custom { name, value } = entry.property.as_ref() {
                map.insert(name.clone(), value.clone());
            }
        }
        Some(Arc::new(map))
    } else {
        parent_vars
    };

    let expanded_buf: Vec<OwnedOrRef<'_>> = if has_deferred {
        static EMPTY_VARS: OnceLock<HashMap<String, String>> = OnceLock::new();
        let vars_ref = node_vars
            .as_deref()
            .unwrap_or_else(|| EMPTY_VARS.get_or_init(HashMap::new));
        let mut resolved = Vec::with_capacity(decls.len());
        for entry in decls {
            match entry.property.as_ref() {
                Property::Custom { .. } => {}
                Property::DeferredVar { name, raw_value } => {
                    if let Some(substituted) = substitute_vars(raw_value, vars_ref)
                        && let Some(parsed) = parse_property_from_str(name, &substituted)
                    {
                        match &parsed {
                            Property::FontSize(_)
                            | Property::ColorScheme(_)
                            | Property::Direction(_) => has_font_scheme_dir = true,
                            Property::Color(_) => has_color = true,
                            Property::LineHeight(_) => has_line_height = true,
                            _ => {}
                        }
                        resolved.push(OwnedOrRef::Owned(Box::new(parsed)));
                    }
                }
                other => resolved.push(OwnedOrRef::Ref(other)),
            }
        }
        resolved
    } else {
        Vec::new()
    };

    let iter_props = |f: &mut dyn FnMut(&Property)| {
        if has_deferred {
            for prop in &expanded_buf {
                f(prop.as_ref());
            }
        } else {
            for entry in decls {
                f(entry.property.as_ref());
            }
        }
    };

    // Pass 1a: resolve `font-size`, `color-scheme`, `direction`, and `color` first so `em`,
    // `currentColor`, and logical inline properties resolve accurately.
    if has_font_scheme_dir {
        let font_size_ctx = UnitContext {
            em: units.parent_em,
            rem: units.rem,
            lh: units.parent_lh,
            rlh: units.rlh,
            vw_100: units.vw_100,
            vh_100: units.vh_100,
        };
        iter_props(&mut |prop| match prop {
            Property::FontSize(val) => {
                computed.font_size = match val {
                    FontSizeValue::Length(len) => {
                        len.resolve_with_context(font_size_ctx, units.parent_em)
                    }
                    FontSizeValue::Smaller => Pt(units.parent_em.raw() / 1.2),
                    FontSizeValue::Larger => Pt(units.parent_em.raw() * 1.2),
                };
                computed.svg_direct_props |= crate::SVG_PROP_FONT_SIZE;
            }
            Property::ColorScheme(cs) => {
                computed.color_scheme = *cs;
            }
            Property::Direction(d) => {
                computed.direction = *d;
                computed.set_dir_auto(false);
            }
            _ => {}
        });
    }
    let color_scheme = computed.color_scheme;
    if has_color {
        let inherited_color = computed.color;
        let inherited_cmyk = computed.cmyk_color();
        iter_props(&mut |prop| {
            if let Property::Color(cv) = prop {
                let (srgb, cmyk) =
                    cv.resolve_with_scheme(inherited_color, inherited_cmyk, color_scheme);
                computed.color = srgb;
                if cmyk.is_some() || computed.cmyk_color().is_some() {
                    computed.inherited_rare_mut().cmyk_color = cmyk;
                }
                computed.svg_direct_props |= crate::SVG_PROP_COLOR;
            }
        });
    }

    // Pass 1b: resolve `line-height` against the element's resolved `font-size` and parent's `lh`
    // so `lh` on all other properties reflects the element's own computed `line-height`.
    if has_line_height {
        let line_height_ctx = UnitContext {
            em: computed.font_size,
            rem: if is_root {
                computed.font_size
            } else {
                units.rem
            },
            lh: units.parent_lh,
            rlh: units.rlh,
            vw_100: units.vw_100,
            vh_100: units.vh_100,
        };
        iter_props(&mut |prop| {
            if let Property::LineHeight(lh) = prop {
                computed.line_height = match lh {
                    LineHeightValue::Normal => LineHeight::Number(1.2),
                    LineHeightValue::Number(n) => {
                        LineHeight::Number(if n.is_finite() { n.max(0.0) } else { 1.2 })
                    }
                    LineHeightValue::Length(len) => {
                        let resolved =
                            len.resolve_with_context(line_height_ctx, computed.font_size);
                        LineHeight::Length(if resolved.raw().is_finite() {
                            Pt(resolved.raw().max(0.0))
                        } else {
                            Pt::ZERO
                        })
                    }
                };
            }
        });
    }

    let resolved_self_lh = computed.resolved_line_height();
    let ctx = UnitContext {
        em: computed.font_size,
        rem: if is_root {
            computed.font_size
        } else {
            units.rem
        },
        lh: resolved_self_lh,
        rlh: if is_root { resolved_self_lh } else { units.rlh },
        vw_100: units.vw_100,
        vh_100: units.vh_100,
    };
    let current_color = computed.color;
    let current_cmyk = computed.cmyk_color();
    let is_rtl = computed.direction == Direction::Rtl;
    let mut pending_borders = PendingBorders::default();
    let mut pending_outline = PendingSideRule::default();
    let mut pending_column_rule = PendingSideRule::default();
    let mut top_border_overridden = false;

    // Pass 2: apply all remaining properties in cascade order.
    iter_props(&mut |prop| {
        if preserve_default_top_border.is_some() && is_top_border_override(prop) {
            top_border_overridden = true;
        }
        match prop {
            Property::Display(d) => computed.display = *d,
            Property::BoxSizing(bs) => computed.box_sizing = *bs,
            Property::Width(sz) => computed.width = resolve_size_len(sz, ctx),
            Property::Height(sz) => computed.height = resolve_size_len(sz, ctx),
            Property::MinWidth(sz) => {
                let v = resolve_size_len(sz, ctx);
                if v != SizeValue::Auto || computed.sizing.is_some() {
                    computed.sizing_mut().min_width = v;
                }
            }
            Property::MaxWidth(sz) => {
                let v = resolve_size_len(sz, ctx);
                if v != SizeValue::Auto || computed.sizing.is_some() {
                    computed.sizing_mut().max_width = v;
                }
            }
            Property::MinHeight(sz) => {
                let v = resolve_size_len(sz, ctx);
                if v != SizeValue::Auto || computed.sizing.is_some() {
                    computed.sizing_mut().min_height = v;
                }
            }
            Property::MaxHeight(sz) => {
                let v = resolve_size_len(sz, ctx);
                if v != SizeValue::Auto || computed.sizing.is_some() {
                    computed.sizing_mut().max_height = v;
                }
            }
            Property::AspectRatio(ar) => {
                if ar.is_some() || computed.sizing.is_some() {
                    computed.sizing_mut().aspect_ratio = *ar;
                }
            }
            Property::Color(_)
            | Property::ColorScheme(_)
            | Property::FontSize(_)
            | Property::LineHeight(_)
            | Property::Direction(_)
            | Property::Custom { .. }
            | Property::DeferredVar { .. } => {}
            Property::UnicodeBidi(ub) => {
                computed.unicode_bidi = *ub;
                if *ub == UnicodeBidi::Plaintext {
                    computed.set_dir_auto(true);
                }
            }
            Property::BackgroundColor(c) => {
                let (srgb, cmyk) = c.resolve_with_scheme(current_color, current_cmyk, color_scheme);
                computed.background_color = srgb;
                if cmyk.is_some() || computed.cmyk.is_some() {
                    computed.cmyk_mut().background_color = cmyk;
                }
            }
            Property::BackgroundImage(imgs) => {
                let resolved: Vec<BackgroundImage> = imgs
                    .iter()
                    .map(|img| resolve_background_image(img, current_color, color_scheme, ctx))
                    .filter(|img| !matches!(img, BackgroundImage::None))
                    .collect();
                if !resolved.is_empty() || computed.background.is_some() {
                    computed.background_mut().images = resolved;
                }
            }
            Property::BackgroundSize(sz) => {
                let v = resolve_background_size(sz, ctx);
                if v != BackgroundSize::Auto || computed.background.is_some() {
                    computed.background_mut().size = v;
                }
            }
            Property::BackgroundPosition(pos) => {
                let v = resolve_background_position(pos, ctx);
                if v != BackgroundPosition::default() || computed.background.is_some() {
                    computed.background_mut().position = v;
                }
            }
            Property::BackgroundRepeat(r) => {
                if *r != BackgroundRepeat::Repeat || computed.background.is_some() {
                    computed.background_mut().repeat = *r;
                }
            }
            Property::BackgroundClip(c) => {
                if *c != crate::BackgroundClip::BorderBox || computed.background.is_some() {
                    computed.background_mut().clip = *c;
                }
            }
            Property::Background(sh) => {
                let (srgb, cmyk) = sh.color.as_ref().map_or((Color::TRANSPARENT, None), |c| {
                    c.resolve_with_scheme(current_color, current_cmyk, color_scheme)
                });
                computed.background_color = srgb;
                if cmyk.is_some() || computed.cmyk.is_some() {
                    computed.cmyk_mut().background_color = cmyk;
                }
                let has_non_color = !sh.images.is_empty()
                    || sh.position.is_some()
                    || sh.size.is_some()
                    || sh.repeat.is_some()
                    || sh.clip.is_some()
                    || sh.origin.is_some();
                if has_non_color || computed.background.is_some() {
                    let bg = computed.background_mut();
                    bg.images = sh
                        .images
                        .iter()
                        .map(|img| resolve_background_image(img, current_color, color_scheme, ctx))
                        .filter(|img| !matches!(img, BackgroundImage::None))
                        .collect();
                    bg.position = sh
                        .position
                        .as_ref()
                        .map_or_else(BackgroundPosition::default, |p| {
                            resolve_background_position(p, ctx)
                        });
                    bg.size = sh
                        .size
                        .as_ref()
                        .map_or(BackgroundSize::Auto, |s| resolve_background_size(s, ctx));
                    bg.repeat = sh.repeat.unwrap_or(BackgroundRepeat::Repeat);
                    bg.clip = sh.clip.unwrap_or(crate::BackgroundClip::BorderBox);
                    bg.origin = sh.origin.unwrap_or(crate::BackgroundOrigin::PaddingBox);
                }
            }
            Property::BoxShadow(shadows) => {
                if !shadows.is_empty() || computed.effects.is_some() {
                    computed.effects_mut().box_shadows = shadows
                        .iter()
                        .map(|s| BoxShadow {
                            inset: s.inset,
                            offset_x: s.offset_x.resolve_with_context(ctx, ctx.em),
                            offset_y: s.offset_y.resolve_with_context(ctx, ctx.em),
                            blur_radius: Pt(s
                                .blur_radius
                                .resolve_with_context(ctx, ctx.em)
                                .raw()
                                .max(0.0)),
                            spread_radius: s.spread_radius.resolve_with_context(ctx, ctx.em),
                            color: resolve_color_val(&s.color, current_color, color_scheme),
                        })
                        .collect();
                }
            }
            Property::Opacity(o) => computed.opacity = o.clamp(0.0, 1.0),
            Property::Visibility(v) => computed.visibility = *v,
            Property::Overflow(ox, oy) => {
                computed.overflow_x = *ox;
                computed.overflow_y = *oy;
            }
            Property::OverflowX(ox) => computed.overflow_x = *ox,
            Property::OverflowY(oy) => computed.overflow_y = *oy,
            Property::Translate(val) => {
                if val.is_some() || computed.effects.is_some() {
                    computed.effects_mut().translate = val
                        .as_ref()
                        .map(|(tx, ty)| (resolve_len_or_pct(tx, ctx), resolve_len_or_pct(ty, ctx)));
                }
            }
            Property::Scale(val) => {
                if val.is_some() || computed.effects.is_some() {
                    computed.effects_mut().scale = *val;
                }
            }
            Property::Rotate(val) => {
                if val.is_some() || computed.effects.is_some() {
                    computed.effects_mut().rotate = *val;
                }
            }
            Property::Filter(ops) => {
                if !ops.is_empty() || computed.effects.is_some() {
                    computed.effects_mut().filters = ops
                        .iter()
                        .map(|op| match op {
                            crate::RawFilterOp::Opacity(a) => crate::FilterOp::Opacity(*a),
                            crate::RawFilterOp::Grayscale(a) => crate::FilterOp::Grayscale(*a),
                            crate::RawFilterOp::Sepia(a) => crate::FilterOp::Sepia(*a),
                            crate::RawFilterOp::Brightness(a) => crate::FilterOp::Brightness(*a),
                            crate::RawFilterOp::Contrast(a) => crate::FilterOp::Contrast(*a),
                            crate::RawFilterOp::Invert(a) => crate::FilterOp::Invert(*a),
                            crate::RawFilterOp::Saturate(a) => crate::FilterOp::Saturate(*a),
                            crate::RawFilterOp::HueRotate(deg) => crate::FilterOp::HueRotate(*deg),
                            crate::RawFilterOp::DropShadow {
                                offset_x,
                                offset_y,
                                blur,
                                color,
                            } => crate::FilterOp::DropShadow {
                                offset_x: offset_x.resolve_with_context(ctx, ctx.em),
                                offset_y: offset_y.resolve_with_context(ctx, ctx.em),
                                blur: Pt(blur.resolve_with_context(ctx, ctx.em).raw().max(0.0)),
                                color: color.to_srgb_with_scheme(current_color, color_scheme),
                            },
                        })
                        .collect();
                }
            }
            Property::Transform(ops) => {
                if !ops.is_empty() || computed.effects.is_some() {
                    computed.effects_mut().transform =
                        ops.iter().map(|op| resolve_transform_op(op, ctx)).collect();
                }
            }
            Property::TransformOrigin(orig) => {
                let v = TransformOrigin {
                    x: resolve_len_or_pct(&orig.x, ctx),
                    y: resolve_len_or_pct(&orig.y, ctx),
                };
                if v != TransformOrigin::default() || computed.effects.is_some() {
                    computed.effects_mut().transform_origin = v;
                }
            }
            Property::FontFamily(f) => computed.font_family = Arc::clone(f),
            Property::FontWeight(w) => computed.font_weight = *w,
            Property::FontStyle(s) => computed.font_style = *s,
            Property::LetterSpacing(len) => {
                computed.letter_spacing = len.resolve_with_context(ctx, ctx.em);
            }
            Property::TextAlign(a) => computed.text_align = *a,
            Property::TextAlignLast(a) => computed.text_align_last = *a,
            Property::TextUnderlineOffset(raw) => {
                let v = match raw {
                    crate::parser::RawTextUnderlineOffset::Auto => crate::TextUnderlineOffset::Auto,
                    crate::parser::RawTextUnderlineOffset::Length(Length::Percent(p)) => {
                        crate::TextUnderlineOffset::Percent(*p)
                    }
                    crate::parser::RawTextUnderlineOffset::Length(len) => {
                        crate::TextUnderlineOffset::Length(len.resolve_with_context(ctx, ctx.em))
                    }
                };
                if computed.text_underline_offset() != v {
                    computed.inherited_rare_mut().text_underline_offset = v;
                }
            }
            Property::TabSize(raw) => {
                let v = match raw {
                    crate::parser::RawTabSize::Number(n) => crate::TabSize::Number(*n),
                    crate::parser::RawTabSize::Length(len) => crate::TabSize::Length(Pt(len
                        .resolve_with_context(ctx, ctx.em)
                        .raw()
                        .max(0.0))),
                };
                if computed.tab_size() != v {
                    computed.inherited_rare_mut().tab_size = v;
                }
            }
            Property::TextTransform(t) => computed.text_transform = *t,
            Property::TextDecoration(raw) => {
                computed.text_decoration.line =
                    raw.line.unwrap_or(crate::visual::TextDecorationLine::NONE);
                computed.text_decoration.style = raw.style.unwrap_or(TextDecorationStyle::Solid);
                computed.text_decoration.color = raw.color.as_ref().and_then(|c| match c {
                    ColorValue::CurrentColor => None,
                    other => Some(other.to_srgb_with_scheme(current_color, color_scheme)),
                });
                computed.text_decoration.thickness = raw
                    .thickness
                    .as_ref()
                    .map_or(TextDecorationThickness::Auto, |t| {
                        resolve_decoration_thickness(t, ctx)
                    });
            }
            Property::TextDecorationLine(line) => computed.text_decoration.line = *line,
            Property::TextDecorationStyle(st) => computed.text_decoration.style = *st,
            Property::TextDecorationColor(c) => {
                computed.text_decoration.color = match c {
                    ColorValue::CurrentColor => None,
                    other => Some(other.to_srgb_with_scheme(current_color, color_scheme)),
                };
            }
            Property::TextDecorationThickness(t) => {
                computed.text_decoration.thickness = resolve_decoration_thickness(t, ctx);
            }
            Property::WhiteSpace(ws) => computed.white_space = *ws,
            Property::TextWrap(mode, style) => {
                computed.text_wrap_mode = *mode;
                computed.text_wrap_style = *style;
            }
            Property::TextWrapMode(mode) => computed.text_wrap_mode = *mode,
            Property::TextWrapStyle(style) => computed.text_wrap_style = *style,
            Property::PlaceItems(align, justify) => {
                let flex = computed.flex_mut();
                flex.align_items = *align;
                flex.justify_items = *justify;
            }
            Property::PlaceContent(align, justify) => {
                let flex = computed.flex_mut();
                flex.align_content = *align;
                flex.justify_content = *justify;
            }
            Property::PlaceSelf(align, justify) => {
                let flex = computed.flex_mut();
                flex.align_self = *align;
                flex.justify_self = *justify;
            }
            Property::OverflowWrap(ow) => computed.overflow_wrap = *ow,
            Property::WordBreak(wb) => computed.word_break = *wb,
            Property::TextIndent(len) => {
                let v = resolve_text_indent(len, ctx);
                if *computed.text_indent() != v {
                    computed.inherited_rare_mut().text_indent = v;
                }
            }
            Property::ListStyle(sh) => {
                let ty = sh.list_type.clone().unwrap_or(ListStyleType::Disc);
                let img = sh.image.clone().unwrap_or(ListStyleImage::None);
                computed.list_style_position = sh.position.unwrap_or(ListStylePosition::Outside);
                if *computed.list_style_type() != ty || *computed.list_style_image() != img {
                    let rare = computed.inherited_rare_mut();
                    rare.list_style_type = ty;
                    rare.list_style_image = img;
                }
            }
            Property::ListStyleType(ty) => {
                if computed.list_style_type() != ty {
                    computed.inherited_rare_mut().list_style_type = ty.clone();
                }
            }
            Property::ListStylePosition(pos) => computed.list_style_position = *pos,
            Property::ListStyleImage(img) => {
                if computed.list_style_image() != img {
                    computed.inherited_rare_mut().list_style_image = img.clone();
                }
            }
            Property::VerticalAlign(v) => computed.vertical_align = *v,
            Property::Margin(b) => {
                match &b.top {
                    MarginLength::Auto => {
                        computed.margin.top = Pt::ZERO;
                        computed.set_margin_top_auto(true);
                    }
                    MarginLength::Length(l) => {
                        computed.margin.top = l.resolve_with_context(ctx, ctx.em);
                        computed.set_margin_top_auto(false);
                    }
                }
                match &b.bottom {
                    MarginLength::Auto => {
                        computed.margin.bottom = Pt::ZERO;
                        computed.set_margin_bottom_auto(true);
                    }
                    MarginLength::Length(l) => {
                        computed.margin.bottom = l.resolve_with_context(ctx, ctx.em);
                        computed.set_margin_bottom_auto(false);
                    }
                }
                match &b.right {
                    MarginLength::Auto => {
                        computed.margin.right = Pt::ZERO;
                        computed.set_margin_right_auto(true);
                    }
                    MarginLength::Length(l) => {
                        computed.margin.right = l.resolve_with_context(ctx, ctx.em);
                        computed.set_margin_right_auto(false);
                    }
                }
                match &b.left {
                    MarginLength::Auto => {
                        computed.margin.left = Pt::ZERO;
                        computed.set_margin_left_auto(true);
                    }
                    MarginLength::Length(l) => {
                        computed.margin.left = l.resolve_with_context(ctx, ctx.em);
                        computed.set_margin_left_auto(false);
                    }
                }
            }
            Property::MarginTop(l) | Property::MarginBlockStart(l) => match l {
                MarginLength::Auto => {
                    computed.margin.top = Pt::ZERO;
                    computed.set_margin_top_auto(true);
                }
                MarginLength::Length(len) => {
                    computed.margin.top = len.resolve_with_context(ctx, ctx.em);
                    computed.set_margin_top_auto(false);
                }
            },
            Property::MarginRight(l) => match l {
                MarginLength::Auto => {
                    computed.margin.right = Pt::ZERO;
                    computed.set_margin_right_auto(true);
                }
                MarginLength::Length(len) => {
                    computed.margin.right = len.resolve_with_context(ctx, ctx.em);
                    computed.set_margin_right_auto(false);
                }
            },
            Property::MarginBottom(l) | Property::MarginBlockEnd(l) => match l {
                MarginLength::Auto => {
                    computed.margin.bottom = Pt::ZERO;
                    computed.set_margin_bottom_auto(true);
                }
                MarginLength::Length(len) => {
                    computed.margin.bottom = len.resolve_with_context(ctx, ctx.em);
                    computed.set_margin_bottom_auto(false);
                }
            },
            Property::MarginLeft(l) => match l {
                MarginLength::Auto => {
                    computed.margin.left = Pt::ZERO;
                    computed.set_margin_left_auto(true);
                }
                MarginLength::Length(len) => {
                    computed.margin.left = len.resolve_with_context(ctx, ctx.em);
                    computed.set_margin_left_auto(false);
                }
            },
            Property::MarginInlineStart(l) => {
                let (val, is_auto) = match l {
                    MarginLength::Auto => (Pt::ZERO, true),
                    MarginLength::Length(len) => (len.resolve_with_context(ctx, ctx.em), false),
                };
                if is_rtl {
                    computed.margin.right = val;
                    computed.set_margin_right_auto(is_auto);
                } else {
                    computed.margin.left = val;
                    computed.set_margin_left_auto(is_auto);
                }
            }
            Property::MarginInlineEnd(l) => {
                let (val, is_auto) = match l {
                    MarginLength::Auto => (Pt::ZERO, true),
                    MarginLength::Length(len) => (len.resolve_with_context(ctx, ctx.em), false),
                };
                if is_rtl {
                    computed.margin.left = val;
                    computed.set_margin_left_auto(is_auto);
                } else {
                    computed.margin.right = val;
                    computed.set_margin_right_auto(is_auto);
                }
            }
            Property::Padding(b) => {
                computed.padding = Edges {
                    top: b.top.resolve_with_context(ctx, ctx.em),
                    right: b.right.resolve_with_context(ctx, ctx.em),
                    bottom: b.bottom.resolve_with_context(ctx, ctx.em),
                    left: b.left.resolve_with_context(ctx, ctx.em),
                };
            }
            Property::PaddingTop(l) | Property::PaddingBlockStart(l) => {
                computed.padding.top = l.resolve_with_context(ctx, ctx.em);
            }
            Property::PaddingRight(l) => {
                computed.padding.right = l.resolve_with_context(ctx, ctx.em);
            }
            Property::PaddingBottom(l) | Property::PaddingBlockEnd(l) => {
                computed.padding.bottom = l.resolve_with_context(ctx, ctx.em);
            }
            Property::PaddingLeft(l) => computed.padding.left = l.resolve_with_context(ctx, ctx.em),
            Property::PaddingInlineStart(l) => {
                let val = l.resolve_with_context(ctx, ctx.em);
                if is_rtl {
                    computed.padding.right = val;
                } else {
                    computed.padding.left = val;
                }
            }
            Property::PaddingInlineEnd(l) => {
                let val = l.resolve_with_context(ctx, ctx.em);
                if is_rtl {
                    computed.padding.left = val;
                } else {
                    computed.padding.right = val;
                }
            }
            Property::Border(sh) => {
                pending_borders.set_side(BorderSideSlot::Top, sh);
                pending_borders.set_side(BorderSideSlot::Right, sh);
                pending_borders.set_side(BorderSideSlot::Bottom, sh);
                pending_borders.set_side(BorderSideSlot::Left, sh);
            }
            Property::BorderTop(sh) | Property::BorderBlockStart(sh) => {
                pending_borders.set_side(BorderSideSlot::Top, sh);
            }
            Property::BorderRight(sh) => pending_borders.set_side(BorderSideSlot::Right, sh),
            Property::BorderBottom(sh) | Property::BorderBlockEnd(sh) => {
                pending_borders.set_side(BorderSideSlot::Bottom, sh);
            }
            Property::BorderLeft(sh) => pending_borders.set_side(BorderSideSlot::Left, sh),
            Property::BorderInlineStart(sh) => pending_borders.set_side(
                if is_rtl {
                    BorderSideSlot::Right
                } else {
                    BorderSideSlot::Left
                },
                sh,
            ),
            Property::BorderInlineEnd(sh) => pending_borders.set_side(
                if is_rtl {
                    BorderSideSlot::Left
                } else {
                    BorderSideSlot::Right
                },
                sh,
            ),
            Property::BorderWidth(b) => {
                pending_borders.top_width = Some(b.top.clone());
                pending_borders.right_width = Some(b.right.clone());
                pending_borders.bottom_width = Some(b.bottom.clone());
                pending_borders.left_width = Some(b.left.clone());
            }
            Property::BorderTopWidth(l) | Property::BorderBlockStartWidth(l) => {
                pending_borders.top_width = Some(l.clone());
            }
            Property::BorderRightWidth(l) => pending_borders.right_width = Some(l.clone()),
            Property::BorderBottomWidth(l) | Property::BorderBlockEndWidth(l) => {
                pending_borders.bottom_width = Some(l.clone());
            }
            Property::BorderLeftWidth(l) => pending_borders.left_width = Some(l.clone()),
            Property::BorderStyle(s) => {
                pending_borders.top_style = Some(*s);
                pending_borders.right_style = Some(*s);
                pending_borders.bottom_style = Some(*s);
                pending_borders.left_style = Some(*s);
            }
            Property::BorderTopStyle(s) | Property::BorderBlockStartStyle(s) => {
                pending_borders.top_style = Some(*s);
            }
            Property::BorderRightStyle(s) => pending_borders.right_style = Some(*s),
            Property::BorderBottomStyle(s) | Property::BorderBlockEndStyle(s) => {
                pending_borders.bottom_style = Some(*s);
            }
            Property::BorderLeftStyle(s) => pending_borders.left_style = Some(*s),
            Property::BorderColor(c) => {
                pending_borders.top_color = Some(c.clone());
                pending_borders.right_color = Some(c.clone());
                pending_borders.bottom_color = Some(c.clone());
                pending_borders.left_color = Some(c.clone());
            }
            Property::BorderTopColor(c) | Property::BorderBlockStartColor(c) => {
                pending_borders.top_color = Some(c.clone());
            }
            Property::BorderRightColor(c) => pending_borders.right_color = Some(c.clone()),
            Property::BorderBottomColor(c) | Property::BorderBlockEndColor(c) => {
                pending_borders.bottom_color = Some(c.clone());
            }
            Property::BorderLeftColor(c) => pending_borders.left_color = Some(c.clone()),
            Property::BorderRadius(r) => {
                computed.border_radius = CornerRadii {
                    top_left: Pt(r.top_left.resolve_with_context(ctx, ctx.em).raw().max(0.0)),
                    top_right: Pt(r.top_right.resolve_with_context(ctx, ctx.em).raw().max(0.0)),
                    bottom_right: Pt(r
                        .bottom_right
                        .resolve_with_context(ctx, ctx.em)
                        .raw()
                        .max(0.0)),
                    bottom_left: Pt(r
                        .bottom_left
                        .resolve_with_context(ctx, ctx.em)
                        .raw()
                        .max(0.0)),
                };
            }
            Property::BorderTopLeftRadius(l) => {
                computed.border_radius.top_left =
                    Pt(l.resolve_with_context(ctx, ctx.em).raw().max(0.0));
            }
            Property::BorderTopRightRadius(l) => {
                computed.border_radius.top_right =
                    Pt(l.resolve_with_context(ctx, ctx.em).raw().max(0.0));
            }
            Property::BorderBottomRightRadius(l) => {
                computed.border_radius.bottom_right =
                    Pt(l.resolve_with_context(ctx, ctx.em).raw().max(0.0));
            }
            Property::BorderBottomLeftRadius(l) => {
                computed.border_radius.bottom_left =
                    Pt(l.resolve_with_context(ctx, ctx.em).raw().max(0.0));
            }
            Property::BorderCollapse(bc) => computed.border_collapse = *bc,
            Property::BorderSpacing(h, v) => {
                computed.border_spacing = (
                    h.resolve_with_context(ctx, ctx.em),
                    v.resolve_with_context(ctx, ctx.em),
                );
            }
            Property::TableLayout(tl) => computed.table_layout = *tl,
            Property::CaptionSide(cs) => computed.caption_side = *cs,
            Property::FlexDirection(d) => computed.flex_mut().direction = *d,
            Property::FlexWrap(w) => computed.flex_mut().wrap = *w,
            Property::FlexFlow(d, w) => {
                let flex = computed.flex_mut();
                if let Some(dir) = d {
                    flex.direction = *dir;
                }
                if let Some(wrap) = w {
                    flex.wrap = *wrap;
                }
            }
            Property::FlexGrow(g) => computed.flex_mut().grow = *g,
            Property::FlexShrink(s) => computed.flex_mut().shrink = *s,
            Property::FlexBasis(b) => computed.flex_mut().basis = resolve_size_len(b, ctx),
            Property::Flex(sh) => {
                let flex = computed.flex_mut();
                flex.grow = sh.grow;
                flex.shrink = sh.shrink;
                flex.basis = resolve_size_len(&sh.basis, ctx);
            }
            Property::JustifyContent(jc) => computed.flex_mut().justify_content = *jc,
            Property::AlignItems(ai) => computed.flex_mut().align_items = *ai,
            Property::AlignSelf(aself) => computed.flex_mut().align_self = *aself,
            Property::AlignContent(ac) => computed.flex_mut().align_content = *ac,
            Property::JustifyItems(ji) => computed.flex_mut().justify_items = *ji,
            Property::JustifySelf(js) => computed.flex_mut().justify_self = *js,
            Property::Gap(g) => {
                let flex = computed.flex_mut();
                flex.row_gap = resolve_gap_len(&g.row, ctx);
                flex.column_gap = resolve_gap_len(&g.column, ctx);
            }
            Property::RowGap(l) => computed.flex_mut().row_gap = resolve_gap_len(l, ctx),
            Property::ColumnGap(l) => computed.flex_mut().column_gap = resolve_gap_len(l, ctx),
            Property::Order(o) => computed.flex_mut().order = *o,
            Property::GridTemplateColumns(entries) => {
                computed.grid_mut().template_columns = entries
                    .iter()
                    .map(|e| resolve_grid_track_entry(e, ctx))
                    .collect();
            }
            Property::GridTemplateRows(entries) => {
                computed.grid_mut().template_rows = entries
                    .iter()
                    .map(|e| resolve_grid_track_entry(e, ctx))
                    .collect();
            }
            Property::GridAutoColumns(tracks) => {
                computed.grid_mut().auto_columns = tracks
                    .iter()
                    .map(|t| resolve_grid_track_size(t, ctx))
                    .collect();
            }
            Property::GridAutoRows(tracks) => {
                computed.grid_mut().auto_rows = tracks
                    .iter()
                    .map(|t| resolve_grid_track_size(t, ctx))
                    .collect();
            }
            Property::GridAutoFlow(flow) => computed.grid_mut().auto_flow = *flow,
            Property::GridColumn(s, e) => {
                let grid = computed.grid_mut();
                grid.column_start = *s;
                grid.column_end = *e;
            }
            Property::GridColumnStart(s) => computed.grid_mut().column_start = *s,
            Property::GridColumnEnd(e) => computed.grid_mut().column_end = *e,
            Property::GridRow(s, e) => {
                let grid = computed.grid_mut();
                grid.row_start = *s;
                grid.row_end = *e;
            }
            Property::GridRowStart(s) => computed.grid_mut().row_start = *s,
            Property::GridRowEnd(e) => computed.grid_mut().row_end = *e,
            Property::ObjectFit(of) => computed.object_fit = *of,
            Property::ObjectPosition(pos) => {
                let v = resolve_background_position(pos, ctx);
                if v != BackgroundPosition::default() || computed.sizing.is_some() {
                    computed.sizing_mut().object_position = v;
                }
            }
            Property::Page(name) => {
                if computed.page() != name.as_deref() {
                    computed.inherited_rare_mut().page.clone_from(name);
                }
            }
            Property::Position(pos) => {
                if computed.position() != pos {
                    computed.positioning_mut().position = pos.clone();
                }
            }
            Property::Top(sz) | Property::InsetBlockStart(sz) => {
                let v = resolve_inset_len(sz, ctx);
                if v != InsetValue::Auto || computed.positioning.is_some() {
                    computed.positioning_mut().top = v;
                }
            }
            Property::Right(sz) => {
                let v = resolve_inset_len(sz, ctx);
                if v != InsetValue::Auto || computed.positioning.is_some() {
                    computed.positioning_mut().right = v;
                }
            }
            Property::Bottom(sz) | Property::InsetBlockEnd(sz) => {
                let v = resolve_inset_len(sz, ctx);
                if v != InsetValue::Auto || computed.positioning.is_some() {
                    computed.positioning_mut().bottom = v;
                }
            }
            Property::Left(sz) => {
                let v = resolve_inset_len(sz, ctx);
                if v != InsetValue::Auto || computed.positioning.is_some() {
                    computed.positioning_mut().left = v;
                }
            }
            Property::Inset(b) => {
                let pos = computed.positioning_mut();
                pos.top = resolve_margin_as_inset(&b.top, ctx);
                pos.right = resolve_margin_as_inset(&b.right, ctx);
                pos.bottom = resolve_margin_as_inset(&b.bottom, ctx);
                pos.left = resolve_margin_as_inset(&b.left, ctx);
            }
            Property::ZIndex(z) => {
                if *z != crate::ZIndex::Auto || computed.positioning.is_some() {
                    computed.positioning_mut().z_index = *z;
                }
            }
            Property::Float(f) => computed.float_mode = *f,
            Property::Clear(c) => computed.clear = *c,
            Property::StringSet(entries) => {
                if !entries.is_empty() || computed.paged.is_some() {
                    computed.paged_mut().string_set.clone_from(entries);
                }
            }
            Property::Content(val) => {
                if computed.content() != val {
                    computed.paged_mut().content = val.clone();
                }
            }
            Property::BookmarkLevel(lvl) => {
                if *lvl != crate::BookmarkLevel::None || computed.paged.is_some() {
                    computed.paged_mut().bookmark_level = *lvl;
                }
            }
            Property::BookmarkLabel(lbl) => {
                if lbl.is_some() || computed.paged.is_some() {
                    computed.paged_mut().bookmark_label.clone_from(lbl);
                }
            }
            Property::BookmarkState(st) => {
                if *st != crate::BookmarkState::Open || computed.paged.is_some() {
                    computed.paged_mut().bookmark_state = *st;
                }
            }
            Property::CounterReset(ops) => {
                if !ops.is_empty() || computed.paged.is_some() {
                    computed.paged_mut().counter_reset.clone_from(ops);
                }
            }
            Property::CounterIncrement(ops) => {
                if !ops.is_empty() || computed.paged.is_some() {
                    computed.paged_mut().counter_increment.clone_from(ops);
                }
            }
            Property::BreakBefore(r) => computed.break_before = *r,
            Property::BreakAfter(r) => computed.break_after = *r,
            Property::BreakInside(r) => computed.break_inside = *r,
            Property::Orphans(n) => computed.orphans = *n,
            Property::Widows(n) => computed.widows = *n,
            Property::ColumnCount(c) => {
                if *c != crate::ColumnCount::Auto || computed.multicol.is_some() {
                    computed.multicol_mut().column_count = *c;
                }
            }
            Property::ColumnWidth(w) => {
                let v = resolve_column_width(w, ctx);
                if v != ColumnWidth::Auto || computed.multicol.is_some() {
                    computed.multicol_mut().column_width = v;
                }
            }
            Property::Columns(sh) => {
                let mc = computed.multicol_mut();
                mc.column_count = sh.count;
                mc.column_width = resolve_column_width(&sh.width, ctx);
            }
            Property::ColumnRule(sh) => pending_column_rule.set(sh),
            Property::ColumnRuleWidth(l) => pending_column_rule.width = Some(l.clone()),
            Property::ColumnRuleStyle(s) => pending_column_rule.style = Some(*s),
            Property::ColumnRuleColor(c) => pending_column_rule.color = Some(c.clone()),
            Property::ColumnSpan(sp) => {
                if *sp != crate::ColumnSpan::None || computed.multicol.is_some() {
                    computed.multicol_mut().column_span = *sp;
                }
            }
            Property::ColumnFill(f) => {
                if *f != crate::ColumnFill::Balance || computed.multicol.is_some() {
                    computed.multicol_mut().column_fill = *f;
                }
            }
            Property::Hyphens(h) => computed.hyphens = *h,
            Property::FontFeatureSettings(list) => {
                if computed.font_feature_settings() != list.as_slice() {
                    computed
                        .inherited_rare_mut()
                        .font_feature_settings
                        .clone_from(list);
                }
            }
            Property::FontVariantNumeric(fvn) => computed.font_variant_numeric = *fvn,
            Property::WordSpacing(l) => computed.word_spacing = l.resolve_with_context(ctx, ctx.em),
            Property::BoxDecorationBreak(b) => computed.box_decoration_break = *b,
            Property::TextOverflow(t) => computed.text_overflow = *t,
            Property::Outline(sh) => pending_outline.set(sh),
            Property::OutlineWidth(l) => pending_outline.width = Some(l.clone()),
            Property::OutlineStyle(s) => pending_outline.style = Some(*s),
            Property::OutlineColor(c) => pending_outline.color = Some(c.clone()),
            Property::OutlineOffset(l) => {
                let v = l.resolve_with_context(ctx, ctx.em);
                if v != Pt::ZERO || computed.effects.is_some() {
                    computed.effects_mut().outline_offset = v;
                }
            }
            Property::ClipPath(cp) => {
                let v = resolve_clip_path(cp, ctx);
                if v != ClipPath::None || computed.effects.is_some() {
                    computed.effects_mut().clip_path = v;
                }
            }
            Property::MixBlendMode(bm) => {
                if *bm != crate::MixBlendMode::Normal || computed.effects.is_some() {
                    computed.effects_mut().mix_blend_mode = *bm;
                }
            }
            Property::TextShadow(raw) => {
                if !raw.is_empty() || !computed.text_shadows().is_empty() {
                    computed.inherited_rare_mut().text_shadows = raw
                        .iter()
                        .map(|s| crate::TextShadow {
                            offset_x: s.offset_x.resolve_with_context(ctx, ctx.em),
                            offset_y: s.offset_y.resolve_with_context(ctx, ctx.em),
                            blur_radius: Pt(s
                                .blur_radius
                                .resolve_with_context(ctx, ctx.em)
                                .raw()
                                .max(0.0)),
                            color: s.color.as_ref().and_then(|c| match c {
                                ColorValue::CurrentColor => None,
                                other => {
                                    Some(other.to_srgb_with_scheme(current_color, color_scheme))
                                }
                            }),
                        })
                        .collect();
                }
            }
            Property::FontVariationSettings(list) => {
                if computed.font_variation_settings() != list.as_slice() {
                    computed
                        .inherited_rare_mut()
                        .font_variation_settings
                        .clone_from(list);
                }
            }
            Property::ContainerType(ct) => {
                if *ct != crate::ContainerType::Normal || computed.paged.is_some() {
                    computed.paged_mut().container_type = *ct;
                }
            }
            Property::ContainerName(names) => {
                if !names.is_empty() || computed.paged.is_some() {
                    computed.paged_mut().container_name.clone_from(names);
                }
            }
            Property::Container(names, ct) => {
                if !names.is_empty()
                    || *ct != crate::ContainerType::Normal
                    || computed.paged.is_some()
                {
                    let paged = computed.paged_mut();
                    paged.container_name.clone_from(names);
                    paged.container_type = *ct;
                }
            }
            Property::GridTemplateAreas(areas) => {
                if !areas.areas.is_empty() || computed.grid.is_some() {
                    computed.grid_mut().template_areas = areas.clone();
                }
            }
            Property::GridArea(val) => match val {
                crate::GridAreaValue::Named(name) => {
                    let grid = computed.grid_mut();
                    grid.area = Some(name.clone());
                    grid.row_start = crate::GridLinePlacement::Auto;
                    grid.row_end = crate::GridLinePlacement::Auto;
                    grid.column_start = crate::GridLinePlacement::Auto;
                    grid.column_end = crate::GridLinePlacement::Auto;
                }
                crate::GridAreaValue::Lines {
                    row_start,
                    column_start,
                    row_end,
                    column_end,
                } => {
                    let grid = computed.grid_mut();
                    grid.area = None;
                    grid.row_start = *row_start;
                    grid.column_start = *column_start;
                    grid.row_end = *row_end;
                    grid.column_end = *column_end;
                }
            },
            Property::MarginInline(start, end) => {
                let (s_val, s_auto) = match start {
                    MarginLength::Auto => (Pt::ZERO, true),
                    MarginLength::Length(len) => (len.resolve_with_context(ctx, ctx.em), false),
                };
                let (e_val, e_auto) = match end {
                    MarginLength::Auto => (Pt::ZERO, true),
                    MarginLength::Length(len) => (len.resolve_with_context(ctx, ctx.em), false),
                };
                if is_rtl {
                    computed.margin.right = s_val;
                    computed.set_margin_right_auto(s_auto);
                    computed.margin.left = e_val;
                    computed.set_margin_left_auto(e_auto);
                } else {
                    computed.margin.left = s_val;
                    computed.set_margin_left_auto(s_auto);
                    computed.margin.right = e_val;
                    computed.set_margin_right_auto(e_auto);
                }
            }
            Property::MarginBlock(start, end) => {
                match start {
                    MarginLength::Auto => {
                        computed.margin.top = Pt::ZERO;
                        computed.set_margin_top_auto(true);
                    }
                    MarginLength::Length(len) => {
                        computed.margin.top = len.resolve_with_context(ctx, ctx.em);
                        computed.set_margin_top_auto(false);
                    }
                }
                match end {
                    MarginLength::Auto => {
                        computed.margin.bottom = Pt::ZERO;
                        computed.set_margin_bottom_auto(true);
                    }
                    MarginLength::Length(len) => {
                        computed.margin.bottom = len.resolve_with_context(ctx, ctx.em);
                        computed.set_margin_bottom_auto(false);
                    }
                }
            }
            Property::PaddingInline(start, end) => {
                let s = start.resolve_with_context(ctx, ctx.em);
                let e = end.resolve_with_context(ctx, ctx.em);
                if is_rtl {
                    computed.padding.right = s;
                    computed.padding.left = e;
                } else {
                    computed.padding.left = s;
                    computed.padding.right = e;
                }
            }
            Property::PaddingBlock(start, end) => {
                computed.padding.top = start.resolve_with_context(ctx, ctx.em);
                computed.padding.bottom = end.resolve_with_context(ctx, ctx.em);
            }
            Property::InsetInline(start, end) => {
                let s = resolve_inset_len(start, ctx);
                let e = resolve_inset_len(end, ctx);
                if s != InsetValue::Auto || e != InsetValue::Auto || computed.positioning.is_some()
                {
                    let pos = computed.positioning_mut();
                    if is_rtl {
                        pos.right = s;
                        pos.left = e;
                    } else {
                        pos.left = s;
                        pos.right = e;
                    }
                }
            }
            Property::InsetInlineStart(v) => {
                let val = resolve_inset_len(v, ctx);
                if val != InsetValue::Auto || computed.positioning.is_some() {
                    let pos = computed.positioning_mut();
                    if is_rtl {
                        pos.right = val;
                    } else {
                        pos.left = val;
                    }
                }
            }
            Property::InsetInlineEnd(v) => {
                let val = resolve_inset_len(v, ctx);
                if val != InsetValue::Auto || computed.positioning.is_some() {
                    let pos = computed.positioning_mut();
                    if is_rtl {
                        pos.left = val;
                    } else {
                        pos.right = val;
                    }
                }
            }
            Property::InsetBlock(start, end) => {
                let s = resolve_inset_len(start, ctx);
                let e = resolve_inset_len(end, ctx);
                if s != InsetValue::Auto || e != InsetValue::Auto || computed.positioning.is_some()
                {
                    let pos = computed.positioning_mut();
                    pos.top = s;
                    pos.bottom = e;
                }
            }
            Property::BorderInline(sh) => {
                pending_borders.set_side(BorderSideSlot::Left, sh);
                pending_borders.set_side(BorderSideSlot::Right, sh);
            }
            Property::BorderBlock(sh) => {
                pending_borders.set_side(BorderSideSlot::Top, sh);
                pending_borders.set_side(BorderSideSlot::Bottom, sh);
            }
            Property::BorderInlineWidth(l) => {
                pending_borders.left_width = Some(l.clone());
                pending_borders.right_width = Some(l.clone());
            }
            Property::BorderBlockWidth(l) => {
                pending_borders.top_width = Some(l.clone());
                pending_borders.bottom_width = Some(l.clone());
            }
            Property::BorderInlineStartWidth(l) => {
                if is_rtl {
                    pending_borders.right_width = Some(l.clone());
                } else {
                    pending_borders.left_width = Some(l.clone());
                }
            }
            Property::BorderInlineEndWidth(l) => {
                if is_rtl {
                    pending_borders.left_width = Some(l.clone());
                } else {
                    pending_borders.right_width = Some(l.clone());
                }
            }
            Property::BorderInlineStyle(s) => {
                pending_borders.left_style = Some(*s);
                pending_borders.right_style = Some(*s);
            }
            Property::BorderBlockStyle(s) => {
                pending_borders.top_style = Some(*s);
                pending_borders.bottom_style = Some(*s);
            }
            Property::BorderInlineStartStyle(s) => {
                if is_rtl {
                    pending_borders.right_style = Some(*s);
                } else {
                    pending_borders.left_style = Some(*s);
                }
            }
            Property::BorderInlineEndStyle(s) => {
                if is_rtl {
                    pending_borders.left_style = Some(*s);
                } else {
                    pending_borders.right_style = Some(*s);
                }
            }
            Property::BorderInlineColor(c) => {
                pending_borders.left_color = Some(c.clone());
                pending_borders.right_color = Some(c.clone());
            }
            Property::BorderBlockColor(c) => {
                pending_borders.top_color = Some(c.clone());
                pending_borders.bottom_color = Some(c.clone());
            }
            Property::BorderInlineStartColor(c) => {
                if is_rtl {
                    pending_borders.right_color = Some(c.clone());
                } else {
                    pending_borders.left_color = Some(c.clone());
                }
            }
            Property::BorderInlineEndColor(c) => {
                if is_rtl {
                    pending_borders.left_color = Some(c.clone());
                } else {
                    pending_borders.right_color = Some(c.clone());
                }
            }
            Property::BorderStartStartRadius(l) => {
                let r = Pt(l.resolve_with_context(ctx, ctx.em).raw().max(0.0));
                if is_rtl {
                    computed.border_radius.top_right = r;
                } else {
                    computed.border_radius.top_left = r;
                }
            }
            Property::BorderStartEndRadius(l) => {
                let r = Pt(l.resolve_with_context(ctx, ctx.em).raw().max(0.0));
                if is_rtl {
                    computed.border_radius.top_left = r;
                } else {
                    computed.border_radius.top_right = r;
                }
            }
            Property::BorderEndStartRadius(l) => {
                let r = Pt(l.resolve_with_context(ctx, ctx.em).raw().max(0.0));
                if is_rtl {
                    computed.border_radius.bottom_right = r;
                } else {
                    computed.border_radius.bottom_left = r;
                }
            }
            Property::BorderEndEndRadius(l) => {
                let r = Pt(l.resolve_with_context(ctx, ctx.em).raw().max(0.0));
                if is_rtl {
                    computed.border_radius.bottom_left = r;
                } else {
                    computed.border_radius.bottom_right = r;
                }
            }
            Property::SvgFill(paint) => {
                computed.svg_mut().fill =
                    Some(resolve_svg_paint(paint, current_color, color_scheme));
                computed.svg_direct_props |= crate::SVG_PROP_FILL;
            }
            Property::SvgStroke(paint) => {
                computed.svg_mut().stroke =
                    Some(resolve_svg_paint(paint, current_color, color_scheme));
                computed.svg_direct_props |= crate::SVG_PROP_STROKE;
            }
            Property::SvgStrokeWidth(len) => {
                computed.svg_mut().stroke_width =
                    Some(Pt(len.resolve_with_context(ctx, ctx.em).raw().max(0.0)));
                computed.svg_direct_props |= crate::SVG_PROP_STROKE_WIDTH;
            }
            Property::SvgFillOpacity(v) => {
                computed.svg_mut().fill_opacity = Some(v.clamp(0.0, 1.0));
                computed.svg_direct_props |= crate::SVG_PROP_FILL_OPACITY;
            }
            Property::SvgStrokeOpacity(v) => {
                computed.svg_mut().stroke_opacity = Some(v.clamp(0.0, 1.0));
                computed.svg_direct_props |= crate::SVG_PROP_STROKE_OPACITY;
            }
            Property::EmptyCells(ec) => computed.empty_cells = *ec,
            Property::LineClamp(lc) => {
                if lc.is_some() || computed.sizing.is_some() {
                    computed.sizing_mut().line_clamp = *lc;
                }
            }
            Property::BackgroundOrigin(bo) => {
                if *bo != crate::BackgroundOrigin::PaddingBox || computed.background.is_some() {
                    computed.background_mut().origin = *bo;
                }
            }
        }
    });

    let (borders, cmyk_borders) =
        pending_borders.resolve(current_color, current_cmyk, color_scheme, ctx);
    computed.borders = borders;
    if let Some(default_top) = preserve_default_top_border
        && !top_border_overridden
    {
        computed.borders.top = default_top;
    }
    if cmyk_borders != BorderCmykColors::default() || computed.cmyk.is_some() {
        computed.cmyk_mut().border_colors = cmyk_borders;
    }
    let (outline, outline_cmyk) =
        pending_outline.resolve(current_color, current_cmyk, color_scheme, ctx);
    if outline != BorderSide::default() || computed.effects.is_some() {
        computed.effects_mut().outline = outline;
    }
    if outline_cmyk.is_some() || computed.cmyk.is_some() {
        computed.cmyk_mut().outline_color = outline_cmyk;
    }
    let (col_rule, col_rule_cmyk) =
        pending_column_rule.resolve(current_color, current_cmyk, color_scheme, ctx);
    if col_rule != BorderSide::default() || computed.multicol.is_some() {
        computed.multicol_mut().column_rule = col_rule;
    }
    if col_rule_cmyk.is_some() || computed.cmyk.is_some() {
        computed.cmyk_mut().column_rule_color = col_rule_cmyk;
    }
    node_vars
}

fn resolve_color_val(c: &ColorValue, current_color: Color, scheme: crate::ColorScheme) -> Color {
    c.to_srgb_with_scheme(current_color, scheme)
}

fn resolve_svg_paint(
    raw: &crate::values::RawSvgPaint,
    current_color: Color,
    scheme: crate::ColorScheme,
) -> crate::SvgPaint {
    match raw {
        crate::values::RawSvgPaint::None => crate::SvgPaint::None,
        crate::values::RawSvgPaint::Url(u) => crate::SvgPaint::Url(u.clone()),
        crate::values::RawSvgPaint::Color(ColorValue::CurrentColor) => {
            crate::SvgPaint::CurrentColor
        }
        crate::values::RawSvgPaint::Color(other) => {
            crate::SvgPaint::Color(other.to_srgb_with_scheme(current_color, scheme))
        }
    }
}

fn resolve_column_width(w: &RawColumnWidth, ctx: UnitContext) -> ColumnWidth {
    match w {
        RawColumnWidth::Auto => ColumnWidth::Auto,
        RawColumnWidth::Length(len) => {
            ColumnWidth::Length(Pt(len.resolve_with_context(ctx, ctx.em).raw().max(0.0)))
        }
    }
}

fn resolve_shape_radius(r: &RawShapeRadius, ctx: UnitContext) -> ShapeRadius {
    match r {
        RawShapeRadius::ClosestSide => ShapeRadius::ClosestSide,
        RawShapeRadius::FarthestSide => ShapeRadius::FarthestSide,
        RawShapeRadius::Length(len) => ShapeRadius::Length(resolve_len_or_pct(len, ctx)),
    }
}

fn resolve_clip_path(raw: &RawClipPath, ctx: UnitContext) -> ClipPath {
    match raw {
        RawClipPath::None => ClipPath::None,
        RawClipPath::Inset {
            top,
            right,
            bottom,
            left,
            round,
        } => ClipPath::Inset {
            top: resolve_len_or_pct(top, ctx),
            right: resolve_len_or_pct(right, ctx),
            bottom: resolve_len_or_pct(bottom, ctx),
            left: resolve_len_or_pct(left, ctx),
            round: round
                .as_ref()
                .map_or_else(ClipCornerRadii::default, |r| ClipCornerRadii {
                    top_left: resolve_len_or_pct(&r.top_left, ctx),
                    top_right: resolve_len_or_pct(&r.top_right, ctx),
                    bottom_right: resolve_len_or_pct(&r.bottom_right, ctx),
                    bottom_left: resolve_len_or_pct(&r.bottom_left, ctx),
                }),
        },
        RawClipPath::Circle { radius, center } => ClipPath::Circle {
            radius: resolve_shape_radius(radius, ctx),
            center: resolve_background_position(center, ctx),
        },
        RawClipPath::Ellipse { rx, ry, center } => ClipPath::Ellipse {
            rx: resolve_shape_radius(rx, ctx),
            ry: resolve_shape_radius(ry, ctx),
            center: resolve_background_position(center, ctx),
        },
        RawClipPath::Polygon { fill_rule, points } => ClipPath::Polygon {
            fill_rule: *fill_rule,
            points: points
                .iter()
                .map(|(x, y)| (resolve_len_or_pct(x, ctx), resolve_len_or_pct(y, ctx)))
                .collect(),
        },
    }
}

fn resolve_len_or_pct(len: &Length, ctx: UnitContext) -> LengthOrPercent {
    match len {
        Length::Percent(p) => LengthOrPercent::Percent(*p),
        other => LengthOrPercent::Length(other.resolve_with_context(ctx, ctx.em)),
    }
}

fn resolve_text_indent(len: &Length, ctx: UnitContext) -> TextIndent {
    match len {
        Length::Percent(p) => TextIndent::Percent(*p),
        Length::Calc(expr) => match expr.to_calc_size_with_context(ctx) {
            CalcSize::Linear {
                percent: 0.0,
                length,
            } => TextIndent::Length(length),
            CalcSize::Linear { percent, length } if length.raw() == 0.0 => {
                TextIndent::Percent(percent)
            }
            other => TextIndent::Calc(Arc::new(other)),
        },
        other => TextIndent::Length(other.resolve_with_context(ctx, ctx.em)),
    }
}

fn resolve_decoration_thickness(
    raw: &RawTextDecorationThickness,
    ctx: UnitContext,
) -> TextDecorationThickness {
    match raw {
        RawTextDecorationThickness::Auto => TextDecorationThickness::Auto,
        RawTextDecorationThickness::FromFont => TextDecorationThickness::FromFont,
        RawTextDecorationThickness::Length(Length::Percent(p)) => {
            TextDecorationThickness::Percent(*p)
        }
        RawTextDecorationThickness::Length(len) => TextDecorationThickness::Length(Pt(len
            .resolve_with_context(ctx, ctx.em)
            .raw()
            .max(0.0))),
    }
}

fn resolve_background_position(
    pos: &RawBackgroundPosition,
    ctx: UnitContext,
) -> BackgroundPosition {
    BackgroundPosition {
        x: resolve_len_or_pct(&pos.x, ctx),
        y: resolve_len_or_pct(&pos.y, ctx),
    }
}

fn resolve_background_size(sz: &RawBackgroundSize, ctx: UnitContext) -> BackgroundSize {
    match sz {
        RawBackgroundSize::Auto => BackgroundSize::Auto,
        RawBackgroundSize::Cover => BackgroundSize::Cover,
        RawBackgroundSize::Contain => BackgroundSize::Contain,
        RawBackgroundSize::Explicit(w, h) => BackgroundSize::Explicit(
            w.as_ref().map(|l| resolve_len_or_pct(l, ctx)),
            h.as_ref().map(|l| resolve_len_or_pct(l, ctx)),
        ),
    }
}

fn resolve_gradient_stops(
    stops: &[RawGradientStop],
    current_color: Color,
    scheme: crate::ColorScheme,
    ctx: UnitContext,
) -> Vec<GradientStop> {
    stops
        .iter()
        .map(|s| GradientStop {
            color: resolve_color_val(&s.color, current_color, scheme),
            position: s.position.as_ref().map(|l| resolve_len_or_pct(l, ctx)),
        })
        .collect()
}

fn resolve_background_image(
    raw: &RawBackgroundImage,
    current_color: Color,
    scheme: crate::ColorScheme,
    ctx: UnitContext,
) -> BackgroundImage {
    match raw {
        RawBackgroundImage::None => BackgroundImage::None,
        RawBackgroundImage::Url(u) => BackgroundImage::Url(u.clone()),
        RawBackgroundImage::LinearGradient {
            direction,
            stops,
            repeating,
        } => BackgroundImage::LinearGradient {
            direction: *direction,
            stops: resolve_gradient_stops(stops, current_color, scheme, ctx),
            repeating: *repeating,
        },
        RawBackgroundImage::RadialGradient {
            shape,
            size,
            position,
            stops,
            repeating,
        } => {
            let resolved_size = match size {
                RawRadialSize::ClosestSide => RadialSize::ClosestSide,
                RawRadialSize::FarthestSide => RadialSize::FarthestSide,
                RawRadialSize::ClosestCorner => RadialSize::ClosestCorner,
                RawRadialSize::FarthestCorner => RadialSize::FarthestCorner,
                RawRadialSize::Explicit(a, b) => RadialSize::Explicit(
                    resolve_len_or_pct(a, ctx),
                    b.as_ref().map(|l| resolve_len_or_pct(l, ctx)),
                ),
            };
            BackgroundImage::RadialGradient {
                shape: *shape,
                size: resolved_size,
                position: resolve_background_position(position, ctx),
                stops: resolve_gradient_stops(stops, current_color, scheme, ctx),
                repeating: *repeating,
            }
        }
        RawBackgroundImage::ConicGradient {
            from_angle,
            position,
            stops,
            repeating,
        } => BackgroundImage::ConicGradient {
            from_angle: *from_angle,
            position: resolve_background_position(position, ctx),
            stops: resolve_gradient_stops(stops, current_color, scheme, ctx),
            repeating: *repeating,
        },
    }
}

fn resolve_transform_op(op: &RawTransformOp, ctx: UnitContext) -> TransformOp {
    match op {
        RawTransformOp::Translate(tx, ty) => {
            TransformOp::Translate(resolve_len_or_pct(tx, ctx), resolve_len_or_pct(ty, ctx))
        }
        RawTransformOp::Scale(sx, sy) => TransformOp::Scale(*sx, *sy),
        RawTransformOp::Rotate(rad) => TransformOp::Rotate(*rad),
        RawTransformOp::Skew(ax, ay) => TransformOp::Skew(*ax, *ay),
        RawTransformOp::Matrix(mat) => TransformOp::Matrix(*mat),
    }
}

fn resolve_size_len(sz: &SizeLength, ctx: UnitContext) -> SizeValue {
    match sz {
        SizeLength::Auto => SizeValue::Auto,
        SizeLength::MinContent => SizeValue::MinContent,
        SizeLength::MaxContent => SizeValue::MaxContent,
        SizeLength::FitContent => SizeValue::FitContent,
        SizeLength::Length(Length::Percent(p)) => SizeValue::Percent(*p),
        SizeLength::Length(Length::Calc(expr)) => {
            simplify_calc_size(expr.to_calc_size_with_context(ctx))
        }
        SizeLength::Length(len) => SizeValue::Length(len.resolve_with_context(ctx, ctx.em)),
    }
}

fn resolve_inset_len(sz: &SizeLength, ctx: UnitContext) -> InsetValue {
    match sz {
        SizeLength::Auto
        | SizeLength::MinContent
        | SizeLength::MaxContent
        | SizeLength::FitContent => InsetValue::Auto,
        SizeLength::Length(Length::Percent(p)) => InsetValue::Percent(*p),
        SizeLength::Length(Length::Calc(expr)) => match expr.to_calc_size_with_context(ctx) {
            CalcSize::Linear {
                percent: 0.0,
                length,
            } => InsetValue::Length(length),
            CalcSize::Linear { percent, length } if length.raw() == 0.0 => {
                InsetValue::Percent(percent)
            }
            other => InsetValue::Calc(Arc::new(other)),
        },
        SizeLength::Length(len) => InsetValue::Length(len.resolve_with_context(ctx, ctx.em)),
    }
}

fn resolve_margin_as_inset(m: &MarginLength, ctx: UnitContext) -> InsetValue {
    match m {
        MarginLength::Auto => InsetValue::Auto,
        MarginLength::Length(len) => resolve_inset_len(&SizeLength::Length(len.clone()), ctx),
    }
}

fn simplify_calc_size(calc: CalcSize) -> SizeValue {
    match calc {
        CalcSize::Linear {
            percent: 0.0,
            length,
        } => SizeValue::Length(length),
        CalcSize::Linear { percent, length } if length.raw() == 0.0 => SizeValue::Percent(percent),
        other => SizeValue::Calc(Arc::new(other)),
    }
}

fn resolve_gap_len(len: &Length, ctx: UnitContext) -> SizeValue {
    match len {
        Length::Percent(p) => SizeValue::Percent(*p),
        Length::Calc(expr) => simplify_calc_size(expr.to_calc_size_with_context(ctx)),
        other => SizeValue::Length(Pt(other.resolve_with_context(ctx, ctx.em).raw().max(0.0))),
    }
}

fn resolve_grid_breadth(b: &RawGridTrackBreadth, ctx: UnitContext) -> GridTrackBreadth {
    match b {
        RawGridTrackBreadth::Auto => GridTrackBreadth::Auto,
        RawGridTrackBreadth::MinContent => GridTrackBreadth::MinContent,
        RawGridTrackBreadth::MaxContent => GridTrackBreadth::MaxContent,
        RawGridTrackBreadth::Fr(fr) => GridTrackBreadth::Fr(*fr),
        RawGridTrackBreadth::Length(Length::Percent(p)) => GridTrackBreadth::Percent(*p),
        RawGridTrackBreadth::Length(Length::Calc(expr)) => {
            match expr.to_calc_size_with_context(ctx) {
                CalcSize::Linear {
                    percent: 0.0,
                    length,
                } => GridTrackBreadth::Length(Pt(length.raw().max(0.0))),
                CalcSize::Linear { percent, length } if length.raw() == 0.0 => {
                    GridTrackBreadth::Percent(percent.max(0.0))
                }
                other => GridTrackBreadth::Length(Pt(other.evaluate(Pt::ZERO).raw().max(0.0))),
            }
        }
        RawGridTrackBreadth::Length(len) => {
            GridTrackBreadth::Length(Pt(len.resolve_with_context(ctx, ctx.em).raw().max(0.0)))
        }
    }
}

fn resolve_grid_track_size(sz: &RawGridTrackSize, ctx: UnitContext) -> GridTrackSize {
    match sz {
        RawGridTrackSize::Single(b) => GridTrackSize::Single(resolve_grid_breadth(b, ctx)),
        RawGridTrackSize::MinMax(min_b, max_b) => GridTrackSize::MinMax(
            resolve_grid_breadth(min_b, ctx),
            resolve_grid_breadth(max_b, ctx),
        ),
    }
}

fn resolve_grid_track_entry(entry: &RawGridTrackEntry, ctx: UnitContext) -> GridTrackEntry {
    match entry {
        RawGridTrackEntry::Single(sz) => GridTrackEntry::Single(resolve_grid_track_size(sz, ctx)),
        RawGridTrackEntry::Repeat(count, tracks) => GridTrackEntry::Repeat(
            *count,
            tracks
                .iter()
                .map(|t| resolve_grid_track_size(t, ctx))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Display, PageSize, TextAlign};

    #[test]
    fn cascades_specificity_inheritance_inline_and_important() {
        let html = r#"
            <!DOCTYPE html>
            <html>
              <head>
                <style>
                  @page { size: letter; margin: 1in 0.5in; }
                  body { color: #112233; font-family: Georgia, serif; font-size: 10pt; }
                  p { color: red; margin: 8pt 12pt; }
                  .highlight { color: blue; padding: 1em; border-bottom: 2px solid; }
                  #lead { color: green; }
                  .override { color: purple !important; }
                </style>
              </head>
              <body>
                <p id="lead" class="highlight">Lead text</p>
                <p class="highlight override" style="color: orange;">Inline vs important</p>
                <p><span>Inherited</span></p>
              </body>
            </html>
        "#;

        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        // @page resolved
        assert_eq!(tree.page.size, PageSize::LETTER);
        assert!((tree.page.margin.top.raw() - 72.0).abs() < 0.01);
        assert!((tree.page.margin.right.raw() - 36.0).abs() < 0.01);

        // <style> is hidden by UA stylesheet
        let style_el = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.tag == "style"))
            .unwrap();
        assert_eq!(tree.get(style_el).display, Display::None);

        // #lead beats .highlight and p; border-bottom uses currentColor (green) & 2px = 1.5pt; padding 1em = 10pt
        let lead = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.id() == Some("lead")))
            .unwrap();
        let lead_style = tree.get(lead);
        assert_eq!(lead_style.color, Color::rgb(0, 128, 0));
        assert_eq!(lead_style.font_family.as_ref(), &["Georgia", "serif"]);
        assert!((lead_style.padding.top.raw() - 10.0).abs() < 0.01);
        assert_eq!(lead_style.borders.bottom.style, BorderStyle::Solid);
        assert!((lead_style.borders.bottom.width.raw() - 1.5).abs() < 0.01);
        assert_eq!(lead_style.borders.bottom.color, Color::rgb(0, 128, 0));

        // Author !important beats inline normal style
        let override_p = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.has_class("override")))
            .unwrap();
        assert_eq!(tree.get(override_p).color, Color::rgb(128, 0, 128));

        // <span> inherits color and font-size from <p> / <body>, does NOT inherit margin
        let span = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.tag == "span"))
            .unwrap();
        let span_style = tree.get(span);
        assert_eq!(span_style.display, Display::Inline);
        assert_eq!(span_style.color, Color::rgb(255, 0, 0));
        assert_eq!(span_style.margin, Edges::default());
        assert_eq!(span_style.text_align, TextAlign::Start);
    }

    #[test]
    fn cascades_table_properties_width_and_auto_margins() {
        let html = r#"
            <style>
              table { width: 42%; margin-left: auto; border-collapse: collapse; table-layout: fixed; caption-side: bottom; }
              td { border-bottom: hidden; vertical-align: bottom; }
              th { text-transform: uppercase; }
              table.sep { border-collapse: separate; border-spacing: 4pt 8pt; }
            </style>
            <table>
              <caption>Summary</caption>
              <thead><tr><th>Item</th></tr></thead>
              <tbody><tr><td>Val</td></tr></tbody>
            </table>
            <table class="sep"><tr><td>A</td></tr></table>
        "#;

        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        let tables: Vec<NodeId> = doc
            .descendants(doc.root())
            .filter(|&id| doc.element(id).is_some_and(|e| e.tag == "table"))
            .collect();
        let t1 = tree.get(tables[0]);
        assert_eq!(t1.width, SizeValue::Percent(42.0));
        assert!(t1.margin_left_auto());
        assert!(!t1.margin_right_auto());
        assert_eq!(t1.border_collapse, crate::BorderCollapse::Collapse);
        assert_eq!(t1.table_layout, crate::TableLayout::Fixed);
        assert_eq!(t1.caption_side, crate::CaptionSide::Bottom);

        let thead = doc
            .descendants(tables[0])
            .find(|&id| doc.element(id).is_some_and(|e| e.tag == "thead"))
            .unwrap();
        assert_eq!(tree.get(thead).display, Display::TableHeaderGroup);

        let td = doc
            .descendants(tables[0])
            .find(|&id| doc.element(id).is_some_and(|e| e.tag == "td"))
            .unwrap();
        // `border-collapse` is inherited from `table`.
        assert_eq!(
            tree.get(td).border_collapse,
            crate::BorderCollapse::Collapse
        );
        assert_eq!(tree.get(td).borders.bottom.style, BorderStyle::Hidden);
        assert_eq!(tree.get(td).vertical_align, crate::VerticalAlign::Bottom);

        let t2 = tree.get(tables[1]);
        assert_eq!(t2.border_collapse, crate::BorderCollapse::Separate);
        assert!((t2.border_spacing.0.raw() - 4.0).abs() < 0.01);
        assert!((t2.border_spacing.1.raw() - 8.0).abs() < 0.01);
    }

    #[test]
    fn cascades_flex_grid_sizing_and_border_radius_properties() {
        let html = r#"
            <style>
              .flex { display: flex; flex-flow: row wrap; justify-content: space-between; align-items: center; gap: 6pt 12pt; border-radius: 6pt; }
              .item { flex: 1; order: -1; box-sizing: border-box; max-width: 50%; }
              .grid { display: grid; grid-template-columns: 100pt repeat(2, minmax(40pt, 1fr)); grid-auto-flow: row dense; }
              .span { grid-column: 1 / span 2; grid-row: 2; }
              img { object-fit: cover; aspect-ratio: 16 / 9; }
            </style>
            <div class="flex"><div class="item">A</div></div>
            <div class="grid"><div class="span">B</div><img src="x.png" /></div>
        "#;

        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        let flex_id = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.has_class("flex")))
            .unwrap();
        let fs = tree.get(flex_id);
        assert_eq!(fs.display, Display::Flex);
        assert_eq!(fs.flex_direction(), crate::FlexDirection::Row);
        assert_eq!(fs.flex_wrap(), crate::FlexWrap::Wrap);
        assert_eq!(fs.justify_content(), crate::JustifyContent::SpaceBetween);
        assert_eq!(fs.align_items(), crate::AlignItems::Center);
        assert_eq!(*fs.row_gap(), SizeValue::Length(Pt(6.0)));
        assert_eq!(*fs.column_gap(), SizeValue::Length(Pt(12.0)));
        assert_eq!(fs.border_radius, CornerRadii::uniform(Pt(6.0)));

        let item_id = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.has_class("item")))
            .unwrap();
        let is = tree.get(item_id);
        assert!((is.flex_grow() - 1.0).abs() < 1e-4);
        assert!((is.flex_shrink() - 1.0).abs() < 1e-4);
        assert_eq!(*is.flex_basis(), SizeValue::Length(Pt::ZERO));
        assert_eq!(is.order(), -1);
        assert_eq!(is.box_sizing, crate::BoxSizing::BorderBox);
        assert_eq!(*is.max_width(), SizeValue::Percent(50.0));

        let grid_id = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.has_class("grid")))
            .unwrap();
        let gs = tree.get(grid_id);
        assert_eq!(gs.display, Display::Grid);
        assert_eq!(gs.grid_template_columns().len(), 2);
        assert_eq!(gs.grid_auto_flow(), crate::GridAutoFlow::RowDense);

        let span_id = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.has_class("span")))
            .unwrap();
        let ss = tree.get(span_id);
        assert_eq!(ss.grid_column_start(), crate::GridLinePlacement::Line(1));
        assert_eq!(ss.grid_column_end(), crate::GridLinePlacement::Span(2));
        assert_eq!(ss.grid_row_start(), crate::GridLinePlacement::Line(2));

        let img_id = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.tag == "img"))
            .unwrap();
        let ims = tree.get(img_id);
        assert_eq!(ims.object_fit, crate::ObjectFit::Cover);
        assert!((ims.aspect_ratio().unwrap() - (16.0 / 9.0)).abs() < 1e-4);
    }

    #[test]
    fn resolves_paged_media_selectors_margin_boxes_and_gcpm_properties() {
        let html = r#"
            <style>
              @page {
                size: A4;
                margin: 20mm;
                @top-left { content: "Doc Header"; font-size: 8pt; }
                @bottom-center { content: "Page " counter(page) " of " counter(pages); }
              }
              @page :first {
                @top-left { content: none; }
              }
              @page :left {
                margin-left: 25mm;
                @top-left { content: string(chapter, first); }
              }
              @page :right {
                margin-right: 25mm;
                @top-right { content: element(running-hdr, last); }
              }
              @page landscape {
                size: A4 landscape;
              }
              .hdr { position: running(running-hdr); }
              h1 { string-set: chapter content(text); bookmark-state: closed; }
              .wide { page: landscape; }
              .no-bm { bookmark-level: none; }
            </style>
            <div class="hdr">Running</div>
            <h1>Chapter One</h1>
            <h2 class="no-bm">Hidden Bookmark</h2>
            <section class="wide"><p>Wide Table</p></section>
        "#;

        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        // Page 1 (:first + :right): `:first` (0,1,0) beats `:right` (0,0,1), so `@top-left` is suppressed!
        let p1 = tree.resolve_page(1, None, false);
        assert!(p1.margin_box(MarginBoxKind::TopLeft).is_none());
        assert!(p1.margin_box(MarginBoxKind::TopRight).is_some());
        assert!(p1.margin_box(MarginBoxKind::BottomCenter).is_some());
        assert!((p1.page.margin.right.raw() - Pt::from_mm(25.0).raw()).abs() < 0.01);

        // Page 2 (:left): gets left margin 25mm and `string(chapter, first)` in `@top-left`.
        let p2 = tree.resolve_page(2, None, false);
        assert!((p2.page.margin.left.raw() - Pt::from_mm(25.0).raw()).abs() < 0.01);
        let p2_tl = p2.margin_box(MarginBoxKind::TopLeft).unwrap();
        assert_eq!(
            *p2_tl.style.content(),
            ContentValue::Items(vec![crate::ContentItem::StringRef {
                name: String::from("chapter"),
                policy: crate::StringPolicy::First,
            }])
        );

        // Named page `landscape` overrides size to A4 landscape.
        let p_land = tree.resolve_page(3, Some("landscape"), false);
        assert_eq!(p_land.page.size, PageSize::A4.landscape());

        // GCPM element properties.
        let hdr = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.has_class("hdr")))
            .unwrap();
        assert_eq!(
            *tree.get(hdr).position(),
            crate::Position::Running(String::from("running-hdr"))
        );

        let h1 = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.tag == "h1"))
            .unwrap();
        assert_eq!(
            tree.get(h1).bookmark_level(),
            crate::BookmarkLevel::Level(1)
        );
        assert_eq!(tree.get(h1).bookmark_state(), crate::BookmarkState::Closed);
        assert_eq!(tree.get(h1).string_set().len(), 1);
        assert_eq!(tree.get(h1).string_set()[0].name, "chapter");

        let h2 = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.has_class("no-bm")))
            .unwrap();
        assert_eq!(tree.get(h2).bookmark_level(), crate::BookmarkLevel::None);

        // `page` property is inherited by `<p>` inside `<section class="wide">`.
        let p_wide = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.tag == "p"))
            .unwrap();
        assert_eq!(tree.get(p_wide).page(), Some("landscape"));
    }

    #[test]
    fn cascades_positioning_floats_toc_and_footnotes() {
        let html = r##"
            <!DOCTYPE html>
            <html>
              <head>
                <style>
                  @page {
                    size: A4;
                    counter-reset: footnote;
                    @footnote {
                      border-top: 1pt solid #334155;
                      padding-top: 6pt;
                      margin-top: 12pt;
                    }
                  }
                  .rel { position: relative; top: -4pt; left: 10pt; z-index: 3; }
                  .abs { position: absolute; inset: 5pt 10pt auto 15pt; z-index: -2; }
                  .fix { position: fixed; bottom: 0; right: 20%; z-index: 10; }
                  .fl { float: left; clear: right; }
                  .clr { clear: both; }
                  .toc a::after { content: leader(dotted) " " target-counter(attr(href), page, lower-roman); }
                  .fn { float: footnote; }
                  .fn::footnote-call { content: "[" counter(footnote) "]"; vertical-align: super; }
                  .fn::footnote-marker { content: counter(footnote) ") "; }
                </style>
              </head>
              <body>
                <div class="rel"><div class="abs">Abs</div></div>
                <div class="fix">Watermark</div>
                <div class="fl">Float</div>
                <div class="clr">Clear</div>
                <div class="toc"><a href="#ch1">Chapter 1</a></div>
                <p>Body<span class="fn">Note text</span></p>
              </body>
            </html>
        "##;

        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        let find_class = |cls: &str| {
            doc.descendants(doc.root())
                .find(|&id| doc.element(id).is_some_and(|e| e.has_class(cls)))
                .unwrap()
        };

        let rel = tree.get(find_class("rel"));
        assert_eq!(*rel.position(), crate::Position::Relative);
        assert_eq!(*rel.top(), InsetValue::Length(Pt(-4.0)));
        assert_eq!(*rel.left(), InsetValue::Length(Pt(10.0)));
        assert_eq!(rel.z_index(), crate::ZIndex::Integer(3));

        let abs = tree.get(find_class("abs"));
        assert_eq!(*abs.position(), crate::Position::Absolute);
        assert_eq!(*abs.top(), InsetValue::Length(Pt(5.0)));
        assert_eq!(*abs.right(), InsetValue::Length(Pt(10.0)));
        assert_eq!(*abs.bottom(), InsetValue::Auto);
        assert_eq!(*abs.left(), InsetValue::Length(Pt(15.0)));
        assert_eq!(abs.z_index(), crate::ZIndex::Integer(-2));

        let fix = tree.get(find_class("fix"));
        assert_eq!(*fix.position(), crate::Position::Fixed);
        assert_eq!(*fix.bottom(), InsetValue::Length(Pt::ZERO));
        assert_eq!(*fix.right(), InsetValue::Percent(20.0));
        assert_eq!(fix.z_index(), crate::ZIndex::Integer(10));

        let fl = tree.get(find_class("fl"));
        assert_eq!(fl.float_mode, FloatMode::Left);
        assert_eq!(fl.clear, crate::ClearMode::Right);

        let clr = tree.get(find_class("clr"));
        assert_eq!(clr.clear, crate::ClearMode::Both);

        let toc_a = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.tag == "a"))
            .unwrap();
        let after = tree
            .after_style(toc_a)
            .expect("expected ::after on ToC link");
        assert_eq!(
            *after.content(),
            ContentValue::Items(vec![
                crate::ContentItem::Leader(crate::LeaderPattern::Dotted),
                crate::ContentItem::Literal(String::from(" ")),
                crate::ContentItem::TargetCounter {
                    target: crate::TargetRef::Attr(String::from("href")),
                    counter: String::from("page"),
                    style: crate::CounterStyle::LowerRoman,
                    custom_style: None,
                },
            ])
        );

        let fn_id = find_class("fn");
        assert_eq!(tree.get(fn_id).float_mode, FloatMode::Footnote);
        let call = tree
            .footnote_call_style(fn_id)
            .expect("expected ::footnote-call");
        assert_eq!(call.vertical_align, crate::VerticalAlign::Super);
        assert!(tree.footnote_marker_style(fn_id).is_some());

        let page1 = tree.resolve_page(1, None, false);
        assert_eq!(page1.footnote_counter_reset, Some(0));
        assert_eq!(page1.footnote_area.borders.top.style, BorderStyle::Solid);
        assert!((page1.footnote_area.padding.top.raw() - 6.0).abs() < 0.01);
        assert!((page1.footnote_area.margin.top.raw() - 12.0).abs() < 0.01);
    }

    #[test]
    fn cascades_custom_properties_var_and_calc_including_paged_media() {
        let html = r#"
            <!DOCTYPE html>
            <html>
              <head>
                <style>
                  :root {
                    --brand: #1e40af;
                    --space: 8pt;
                    --page-margin: calc(10mm + 5mm);
                    --cycle-a: var(--cycle-b);
                    --cycle-b: var(--cycle-a);
                  }
                  @page {
                    size: A4;
                    margin: var(--page-margin);
                    @top-left {
                      content: "Report";
                      color: var(--brand);
                      font-size: calc(var(--space) + 1pt);
                    }
                  }
                  .card {
                    --space: 12pt;
                    color: var(--brand);
                    padding: var(--space) calc(var(--space) * 2);
                    border-bottom: 2px solid var(--brand);
                    width: calc(100% - var(--space) * 2);
                    max-width: min(100%, 400pt);
                    font-size: clamp(10pt, 1.5rem, 16pt);
                  }
                  .child {
                    margin-top: var(--space);
                    color: var(--cycle-a, #dc2626);
                  }
                </style>
              </head>
              <body>
                <div class="card">
                  <p class="child" style="padding-left: calc(var(--space) / 2);">Hello</p>
                </div>
              </body>
            </html>
        "#;

        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        // @page resolved `var(--page-margin)` = `calc(10mm + 5mm)` = 15mm!
        let p1 = tree.resolve_page(1, None, false);
        assert!((p1.page.margin.top.raw() - Pt::from_mm(15.0).raw()).abs() < 0.05);
        let tl = p1.margin_box(MarginBoxKind::TopLeft).unwrap();
        assert_eq!(tl.style.color, Color::rgb(30, 64, 175));
        assert!(
            (tl.style.font_size.raw() - 9.0).abs() < 0.05,
            "expected 9pt, got {:?}",
            tl.style.font_size
        );

        let card = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.has_class("card")))
            .unwrap();
        let cs = tree.get(card);
        assert_eq!(cs.color, Color::rgb(30, 64, 175));
        assert!((cs.padding.top.raw() - 12.0).abs() < 0.01);
        assert!((cs.padding.right.raw() - 24.0).abs() < 0.01);
        assert_eq!(cs.borders.bottom.color, Color::rgb(30, 64, 175));
        assert!((cs.width.resolve(Pt(500.0)).unwrap().raw() - 476.0).abs() < 0.01);
        assert!((cs.max_width().resolve(Pt(500.0)).unwrap().raw() - 400.0).abs() < 0.01);
        assert!((cs.max_width().resolve(Pt(300.0)).unwrap().raw() - 300.0).abs() < 0.01);
        // clamp(10pt, 1.5 * 12pt = 18pt, 16pt) == 16pt
        assert!((cs.font_size.raw() - 16.0).abs() < 0.01);

        // Child inherits scoped `--space: 12pt`, uses fallback on cyclic var, and evaluates inline `calc(var(--space) / 2)`.
        let child = doc
            .descendants(doc.root())
            .find(|&id| doc.element(id).is_some_and(|e| e.has_class("child")))
            .unwrap();
        let chs = tree.get(child);
        assert!((chs.margin.top.raw() - 12.0).abs() < 0.01);
        assert_eq!(chs.color, Color::rgb(220, 38, 38));
        assert!((chs.padding.left.raw() - 6.0).abs() < 0.01);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cascades_everyday_css_typography_lists_backgrounds_shadows_and_transforms() {
        use crate::visual::{
            GradientDirection, Overflow, OverflowWrap, RadialShape, Visibility, WhiteSpace,
            WordBreak, compute_transform_matrix,
        };

        let html = r#"
            <html>
              <head>
                <style>
                  :root { --accent: #ef4444; }
                  .typo {
                    text-decoration: underline wavy var(--accent) 2px;
                    white-space: pre-wrap;
                    overflow-wrap: break-word;
                    word-break: break-all;
                    text-indent: 24pt;
                    text-transform: capitalize;
                  }
                  .box {
                    overflow: hidden;
                    opacity: 0.65;
                    visibility: hidden;
                    background: linear-gradient(45deg, #1d4ed8, #9333ea 50%, #ec4899),
                                radial-gradient(circle at center, #fff, transparent);
                    background-size: cover;
                    background-repeat: no-repeat;
                    box-shadow: 0 4pt 12pt -2pt rgba(0, 0, 0, 0.25), inset 0 1pt 2pt #ffffff;
                    transform: translate(10pt, 20%) rotate(90deg) scale(2);
                    transform-origin: left top;
                  }
                  .box .shown { visibility: visible; }
                  .badge::before { content: "[" attr(data-code) "] "; color: var(--accent); }
                  .badge:after { content: "!"; display: block; }
                  .empty-pe::before { content: none; }
                  ul.custom { list-style: square inside; }
                  ol.roman { list-style-type: lower-roman; list-style-position: outside; }
                </style>
              </head>
              <body>
                <p class="typo">hello world</p>
                <div class="box"><span class="shown">Visible child</span></div>
                <div class="badge" data-code="OK">Body</div>
                <div class="empty-pe">No pseudo</div>
                <ul class="custom"><li>One</li></ul>
                <ol class="roman"><li>Two</li></ol>
              </body>
            </html>
        "#;

        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        let find_class = |cls: &str| {
            doc.descendants(doc.root())
                .find(|&id| doc.element(id).is_some_and(|e| e.has_class(cls)))
                .unwrap()
        };

        let typo = tree.get(find_class("typo"));
        assert!(typo.text_decoration.line.underline);
        assert!(!typo.text_decoration.line.line_through);
        assert_eq!(typo.text_decoration.style, TextDecorationStyle::Wavy);
        assert_eq!(typo.text_decoration.color, Some(Color::rgb(239, 68, 68)));
        assert_eq!(
            typo.text_decoration.thickness,
            TextDecorationThickness::Length(Pt::from_px(2.0))
        );
        assert_eq!(typo.white_space, WhiteSpace::PreWrap);
        assert_eq!(typo.overflow_wrap, OverflowWrap::BreakWord);
        assert_eq!(typo.word_break, WordBreak::BreakAll);
        assert_eq!(*typo.text_indent(), TextIndent::Length(Pt(24.0)));
        assert_eq!(typo.text_transform, crate::TextTransform::Capitalize);

        let box_style = tree.get(find_class("box"));
        assert_eq!(box_style.overflow_x, Overflow::Hidden);
        assert_eq!(box_style.overflow_y, Overflow::Hidden);
        assert!((box_style.opacity - 0.65).abs() < 1e-4);
        assert_eq!(box_style.visibility, Visibility::Hidden);
        assert_eq!(box_style.background_images().len(), 2);
        assert!(matches!(
            &box_style.background_images()[0],
            BackgroundImage::LinearGradient {
                direction: GradientDirection::Angle(deg),
                stops,
                repeating: false,
            } if (*deg - 45.0).abs() < 1e-3 && stops.len() == 3
        ));
        assert!(matches!(
            &box_style.background_images()[1],
            BackgroundImage::RadialGradient {
                shape: RadialShape::Circle,
                ..
            }
        ));
        assert_eq!(box_style.background_size(), BackgroundSize::Cover);
        assert_eq!(box_style.background_repeat(), BackgroundRepeat::NoRepeat);
        assert_eq!(box_style.box_shadows().len(), 2);
        assert!(!box_style.box_shadows()[0].inset);
        assert!(box_style.box_shadows()[1].inset);
        assert_eq!(box_style.transform().len(), 3);
        let mat = compute_transform_matrix(
            box_style.transform(),
            box_style.transform_origin(),
            0.0,
            0.0,
            100.0,
            50.0,
        );
        // Translate(10, 10) * Rotate(90deg) * Scale(2, 2): maps (1, 0) -> (10, 12), (0, 0) -> (10, 10)
        assert!((mat[4] - 10.0).abs() < 1e-3);
        assert!((mat[5] - 10.0).abs() < 1e-3);

        // Descendant overrides inherited `visibility: hidden` back to `visible`.
        assert_eq!(
            tree.get(find_class("shown")).visibility,
            Visibility::Visible
        );

        // `::before` and `:after` pseudo-elements resolved (with `var(--accent)`!).
        let badge_id = find_class("badge");
        let before = tree.before_style(badge_id).expect("expected ::before");
        assert_eq!(before.display, Display::Inline);
        assert_eq!(before.color, Color::rgb(239, 68, 68));
        let after = tree.after_style(badge_id).expect("expected :after");
        assert_eq!(after.display, Display::Block);
        assert!(tree.before_style(find_class("empty-pe")).is_none());

        // List styles inherit to `<li>`.
        let ul_style = tree.get(find_class("custom"));
        assert_eq!(*ul_style.list_style_type(), ListStyleType::Square);
        assert_eq!(ul_style.list_style_position, ListStylePosition::Inside);
        let ol_style = tree.get(find_class("roman"));
        assert_eq!(*ol_style.list_style_type(), ListStyleType::LowerRoman);
        assert_eq!(ol_style.list_style_position, ListStylePosition::Outside);
    }

    #[test]
    fn cascades_layer_precedence_normal_important_nested_and_page() {
        let html = r#"
            <style>
              @layer a, b;
              @layer a.sub {
                .sub-test { color: red; }
                .imp-test { color: green !important; }
              }
              @layer a {
                #high { color: red; }
                .sub-test { color: blue; }
                .imp-test { color: orange !important; }
              }
              @layer b {
                p.low { color: green; }
                .imp-test { color: purple !important; }
                .imp-vs-unlayered { color: cyan !important; }
              }
              @layer {
                .anon { color: magenta; }
              }
              .anon { color: black; }
              .imp-vs-unlayered { color: brown !important; }
              .unlayered-wins { color: teal; }
              @layer b {
                #layered-id { color: red; }
              }
              @layer a {
                @page { size: A5; bleed: 1mm; marks: cross; }
              }
              @layer b {
                @page { size: letter; bleed: 3mm; }
              }
            </style>
            <body>
              <p id="high" class="low">Normal layer beats specificity</p>
              <p class="sub-test">Parent layer beats sub-layer</p>
              <p class="imp-test">Earlier sub-layer !important beats later layers</p>
              <p class="imp-vs-unlayered">Layered !important beats unlayered !important</p>
              <p id="layered-id" class="unlayered-wins">Unlayered beats layered</p>
              <p class="anon">Unlayered beats anonymous layer</p>
            </body>
        "#;

        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        let by_id = |id: &str| {
            doc.descendants(doc.root())
                .find(|&n| doc.element(n).is_some_and(|e| e.id() == Some(id)))
                .unwrap()
        };
        let by_class = |cls: &str| {
            doc.descendants(doc.root())
                .find(|&n| doc.element(n).is_some_and(|e| e.has_class(cls)))
                .unwrap()
        };

        // Layer b `p.low` beats layer a `#high` (normal).
        assert_eq!(tree.get(by_id("high")).color, Color::rgb(0, 128, 0));
        // Layer `a` direct rule beats sub-layer `a.sub`.
        assert_eq!(tree.get(by_class("sub-test")).color, Color::rgb(0, 0, 255));
        // Reversed `!important`: `a.sub` (rank 0) beats `a` (rank 1) and `b` (rank 2).
        assert_eq!(tree.get(by_class("imp-test")).color, Color::rgb(0, 128, 0));
        // Layered `!important` beats unlayered `!important`.
        assert_eq!(
            tree.get(by_class("imp-vs-unlayered")).color,
            Color::rgb(0, 255, 255)
        );
        // Unlayered normal beats layered `#id`.
        assert_eq!(tree.get(by_id("layered-id")).color, Color::rgb(0, 128, 128));
        // Unlayered normal beats anonymous layer.
        assert_eq!(tree.get(by_class("anon")).color, Color::rgb(0, 0, 0));

        // `@page` respects layer order (layer b overrides layer a).
        let p1 = tree.resolve_page(1, None, false);
        assert_eq!(p1.page.size, crate::PageSize::LETTER);
        assert_eq!(p1.bleed, PageBleed::Length(Pt::from_mm(3.0)));
        assert_eq!(
            p1.marks,
            PageMarks {
                crop: false,
                cross: true
            }
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cascades_nesting_first_letter_first_line_and_all_v030_properties() {
        use crate::modern::{
            BoxDecorationBreak, ClipFillRule, ColumnCount, ColumnFill, ColumnSpan,
            FontFeatureSetting, Hyphens, NumericFigure, NumericSpacing, TextOverflow,
        };

        let html = r#"
            <style>
              :root {
                --bleed: 4mm;
                --ink: device-cmyk(0 1 1 0);
                --gap: 12pt;
              }
              @page {
                size: A4;
                bleed: var(--bleed);
                marks: crop cross;
                background-color: device-cmyk(0 0 0 0.05);
              }
              .article {
                columns: 3 120pt;
                column-gap: calc(var(--gap) + 4pt);
                column-rule: 1pt solid var(--ink);
                column-fill: auto;
                hyphens: auto;
                font-feature-settings: "tnum" 1, "liga" off;
                font-variant-numeric: tabular-nums lining-nums slashed-zero;
                word-spacing: 0.25em;
                color: var(--ink);
                background-color: device-cmyk(0.1 0.2 0.3 0.0 / 0.8);
                border: 2pt solid currentColor;
                outline: 1pt dashed device-cmyk(1 0 0 0);
                outline-offset: -2pt;
                box-decoration-break: clone;
                text-overflow: ellipsis;
                clip-path: polygon(evenodd, 0% 0%, 100% 0%, 100% 100%, 0% 100%);
                > h1 { column-span: all; }
                &::first-letter { font-size: 24pt; color: #000; }
                &::first-line { font-weight: 700; }
                span { font-style: italic; }
              }
              .card, .panel {
                .label { letter-spacing: 1pt; }
              }
              .box-override {
                color: #222;
                background-color: #fff;
              }
            </style>
            <body>
              <article class="article">
                <h1>Title</h1>
                <p class="child"><span>Hello</span></p>
                <p class="box-override">Reset CMYK</p>
              </article>
              <div class="panel"><span class="label">Nested list</span></div>
            </body>
        "#;

        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        let by_class = |cls: &str| {
            doc.descendants(doc.root())
                .find(|&n| doc.element(n).is_some_and(|e| e.has_class(cls)))
                .unwrap()
        };
        let by_tag = |tag: &str| {
            doc.descendants(doc.root())
                .find(|&n| doc.element(n).is_some_and(|e| e.tag == tag))
                .unwrap()
        };

        // `@page` bleed/marks/CMYK background via `var()`.
        let p1 = tree.resolve_page(1, None, false);
        assert_eq!(p1.bleed, PageBleed::Length(Pt::from_mm(4.0)));
        assert_eq!(
            p1.marks,
            PageMarks {
                crop: true,
                cross: true
            }
        );
        assert_eq!(
            p1.cmyk_background_color,
            Some(CmykColor::new(0.0, 0.0, 0.0, 0.05))
        );

        let art_id = by_class("article");
        let art = tree.get(art_id);
        assert_eq!(art.column_count(), ColumnCount::Count(3));
        assert_eq!(art.column_width(), ColumnWidth::Length(Pt(120.0)));
        assert_eq!(*art.column_gap(), SizeValue::Length(Pt(16.0)));
        assert_eq!(art.column_rule().style, BorderStyle::Solid);
        assert_eq!(art.column_rule().width, Pt(1.0));
        assert_eq!(
            art.cmyk_column_rule_color(),
            Some(CmykColor::new(0.0, 1.0, 1.0, 0.0))
        );
        assert_eq!(art.column_fill(), ColumnFill::Auto);
        assert_eq!(art.hyphens, Hyphens::Auto);
        assert_eq!(
            art.font_feature_settings(),
            &[
                FontFeatureSetting {
                    tag: *b"tnum",
                    value: 1
                },
                FontFeatureSetting {
                    tag: *b"liga",
                    value: 0
                },
            ]
        );
        assert_eq!(
            art.font_variant_numeric.spacing,
            Some(NumericSpacing::TabularNums)
        );
        assert_eq!(
            art.font_variant_numeric.figure,
            Some(NumericFigure::LiningNums)
        );
        assert!(art.font_variant_numeric.slashed_zero);
        assert!((art.word_spacing.raw() - 3.0).abs() < 1e-3); // 0.25em * 12pt
        assert_eq!(art.cmyk_color(), Some(CmykColor::new(0.0, 1.0, 1.0, 0.0)));
        assert_eq!(art.color, Color::rgb(255, 0, 0));
        assert_eq!(
            art.cmyk_background_color(),
            Some(CmykColor::with_alpha(0.1, 0.2, 0.3, 0.0, 0.8))
        );
        // `currentColor` propagated CMYK to border.
        assert_eq!(
            art.cmyk_border_colors().top,
            Some(CmykColor::new(0.0, 1.0, 1.0, 0.0))
        );
        assert_eq!(art.outline().style, BorderStyle::Dashed);
        assert_eq!(art.outline().width, Pt(1.0));
        assert_eq!(art.outline_offset(), Pt(-2.0));
        assert_eq!(
            art.cmyk_outline_color(),
            Some(CmykColor::new(1.0, 0.0, 0.0, 0.0))
        );
        assert_eq!(art.box_decoration_break, BoxDecorationBreak::Clone);
        assert_eq!(art.text_overflow, TextOverflow::Ellipsis);
        assert!(matches!(
            art.clip_path(),
            ClipPath::Polygon {
                fill_rule: ClipFillRule::EvenOdd,
                points,
            } if points.len() == 4
        ));

        // Inheritance of hyphens, font-feature-settings, font-variant-numeric, word-spacing, cmyk_color.
        let child = tree.get(by_class("child"));
        assert_eq!(child.hyphens, Hyphens::Auto);
        assert_eq!(child.font_feature_settings().len(), 2);
        assert!(child.font_variant_numeric.slashed_zero);
        assert!((child.word_spacing.raw() - 3.0).abs() < 1e-3);
        assert_eq!(child.cmyk_color(), Some(CmykColor::new(0.0, 1.0, 1.0, 0.0)));

        // Non-CMYK override clears `cmyk_color` and `cmyk_background_color`.
        let reset = tree.get(by_class("box-override"));
        assert_eq!(reset.cmyk_color(), None);
        assert_eq!(reset.cmyk_background_color(), None);

        // Nested rules & pseudo-elements.
        assert_eq!(tree.get(by_tag("h1")).column_span(), ColumnSpan::All);
        assert_eq!(
            tree.get(by_tag("span")).font_style,
            crate::FontStyle::Italic
        );
        assert_eq!(tree.first_letter_style(art_id).unwrap().font_size, Pt(24.0));
        assert_eq!(tree.first_letter_style(art_id).unwrap().cmyk_color(), None);
        assert_eq!(tree.first_line_style(art_id).unwrap().font_weight, 700);
        assert_eq!(tree.get(by_class("label")).letter_spacing, Pt(1.0));
    }

    #[test]
    fn page_layers_and_deferred_var_respect_cascade_order() {
        let html = r"
            <style>
              :root { --b: 9mm; }
              @layer base, override;
              @layer override {
                @page { size: letter; bleed: 2mm; }
              }
              @layer base {
                @page { size: A5; bleed: var(--b); }
              }
              @page same {
                bleed: var(--b);
                bleed: 4mm;
              }
            </style>
            <body><p>Hello</p></body>
        ";
        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        // Legacy `StyleTree::page` respects `@layer` order (`override` beats `base` even though declared first).
        assert_eq!(tree.page.size, crate::PageSize::LETTER);
        // Cross-rule: later layer literal `bleed: 2mm` beats earlier layer `bleed: var(--b)`.
        assert_eq!(
            tree.resolve_page(1, None, false).bleed,
            PageBleed::Length(Pt::from_mm(2.0))
        );
        // Same-rule: later literal `bleed: 4mm` beats earlier `bleed: var(--b)`.
        assert_eq!(
            tree.resolve_page(1, Some("same"), false).bleed,
            PageBleed::Length(Pt::from_mm(4.0))
        );
    }

    #[test]
    fn owned_or_ref_and_property_sizes_stay_compact() {
        assert!(
            std::mem::size_of::<OwnedOrRef<'_>>() <= 24,
            "OwnedOrRef grew to {} bytes",
            std::mem::size_of::<OwnedOrRef<'_>>()
        );
        assert!(
            std::mem::size_of::<Property>() <= 80,
            "Property grew to {} bytes",
            std::mem::size_of::<Property>()
        );
    }

    #[test]
    fn bucket_index_routes_id_class_tag_and_deduplicates_multi_selector_rules() {
        let css = r"
            #hero { color: #112233; }
            .card.primary { padding: 10pt; }
            div, .card, #hero { margin-top: 8pt; }
            .dup { margin-bottom: 6pt; }
            p { font-size: 14pt; }
            * { box-sizing: border-box; }
        ";
        let sheet = crate::parser::parse_stylesheet(css);
        let index = RuleIndex::build(&sheet);
        assert!(!index.needs_dom_index);
        assert!(index.normal.by_id.contains_key("hero"));
        assert!(index.normal.by_class.contains_key("card"));
        assert!(index.normal.by_class.contains_key("dup"));
        assert!(index.normal.by_tag.contains_key("div"));
        assert!(index.normal.by_tag.contains_key("p"));
        assert_eq!(index.normal.universal.len(), 1);

        let html = r#"
            <body>
              <div id="hero" class="card primary dup dup"><p>Hi</p></div>
            </body>
        "#;
        let doc = Document::parse_html(html).unwrap();
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());
        let hero_id = doc
            .descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| e.id() == Some("hero")))
            .unwrap();
        let p_id = doc
            .descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| e.tag == "p"))
            .unwrap();

        let hero = tree.get(hero_id);
        assert_eq!(hero.color, Color::rgb(0x11, 0x22, 0x33));
        assert_eq!(hero.padding.top, Pt(10.0));
        assert_eq!(hero.margin.top, Pt(8.0));
        assert_eq!(hero.margin.bottom, Pt(6.0));
        assert_eq!(hero.box_sizing, crate::BoxSizing::BorderBox);
        assert_eq!(tree.get(p_id).font_size, Pt(14.0));
    }

    #[test]
    fn property_registry_fast_path_shares_arc_and_resets_non_inheriting() {
        let html = r#"
            <style>
              @property --accent { syntax: '<color>'; inherits: true; initial-value: #112233; }
              @property --local { syntax: '<length>'; inherits: false; initial-value: 4pt; }
              .override { --accent: #445566; --local: 12pt; }
              .use-vars { color: var(--accent); padding-top: var(--local); }
            </style>
            <body>
              <div id="a" class="use-vars">
                <div id="b" class="use-vars">
                  <div id="c" class="override use-vars">
                    <div id="d" class="use-vars">
                      <div id="e" class="use-vars"></div>
                    </div>
                  </div>
                </div>
              </div>
            </body>
        "#;
        let doc = Document::parse_html(html).unwrap();
        let mut sheet = Stylesheet::default();
        for css in doc.style_sheets() {
            crate::parser::parse_stylesheet_into(&css, &mut sheet);
        }
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());
        let by_id = |id: &str| {
            doc.descendants(doc.root())
                .find(|&n| doc.element(n).is_some_and(|e| e.id() == Some(id)))
                .unwrap()
        };
        let (node_a, node_b, node_c, node_d, node_e) =
            (by_id("a"), by_id("b"), by_id("c"), by_id("d"), by_id("e"));

        // `a` and `b` have no custom declarations and share the exact same Arc defaults map.
        assert!(Arc::ptr_eq(
            tree.custom_vars[node_a.index()].as_ref().unwrap(),
            tree.custom_vars[node_b.index()].as_ref().unwrap()
        ));
        assert_eq!(tree.get(node_a).color, Color::rgb(0x11, 0x22, 0x33));
        assert_eq!(tree.get(node_a).padding.top, Pt(4.0));

        // `c` overrides both `--accent` (inherited) and `--local` (non-inherited).
        assert_eq!(tree.get(node_c).color, Color::rgb(0x44, 0x55, 0x66));
        assert_eq!(tree.get(node_c).padding.top, Pt(12.0));

        // `d` inherits `--accent` (#445566) and resets `--local` back to 4pt.
        assert_eq!(tree.get(node_d).color, Color::rgb(0x44, 0x55, 0x66));
        assert_eq!(tree.get(node_d).padding.top, Pt(4.0));

        // `e` shares `d`'s Arc directly (zero HashMap clone once non-inheriting holds initial).
        assert!(Arc::ptr_eq(
            tree.custom_vars[node_d.index()].as_ref().unwrap(),
            tree.custom_vars[node_e.index()].as_ref().unwrap()
        ));
        assert_eq!(tree.get(node_e).color, Color::rgb(0x44, 0x55, 0x66));
        assert_eq!(tree.get(node_e).padding.top, Pt(4.0));
    }

    #[test]
    fn needs_dom_index_detects_structural_pseudos_and_sibling_combinators() {
        let plain = crate::parser::parse_stylesheet("div > .a p:root:empty { color: red; }");
        assert!(!RuleIndex::build(&plain).needs_dom_index);

        let nth = crate::parser::parse_stylesheet("li:nth-child(2n) { color: red; }");
        assert!(RuleIndex::build(&nth).needs_dom_index);

        let sib = crate::parser::parse_stylesheet("h2 + p { margin-top: 0; }");
        assert!(RuleIndex::build(&sib).needs_dom_index);

        let nested = crate::parser::parse_stylesheet("div:is(.a, li:last-child) { color: blue; }");
        assert!(RuleIndex::build(&nested).needs_dom_index);

        let has_sib = crate::parser::parse_stylesheet("h2:has(~ .note) { color: green; }");
        assert!(RuleIndex::build(&has_sib).needs_dom_index);
    }

    #[test]
    fn root_rem_rlh_line_height_inheritance_and_zero_font_size() {
        let doc = pagedom_dom::parse_html(
            r#"<html><body>
                <div class="num"><span class="child">a</span></div>
                <div class="len"><span class="child">b</span></div>
                <div class="zero">c</div>
            </body></html>"#,
        )
        .unwrap();
        let sheet = crate::parser::parse_stylesheet(
            "
            html { font-size: 20pt; line-height: 30pt; padding-left: 2rem; margin-top: 1rlh; }
            .num { font-size: 10pt; line-height: 1.5; }
            .num .child { font-size: 20pt; }
            .len { font-size: 10pt; line-height: 20pt; }
            .len .child { font-size: 30pt; }
            .zero { font-size: 0; line-height: 2em; margin-top: 1lh; }
            ",
        );
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());
        let html_id = doc
            .descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| e.tag == "html"))
            .unwrap();
        let hs = tree.get(html_id);
        assert!((hs.padding.left.raw() - 40.0).abs() < 0.01);
        assert!((hs.margin.top.raw() - 30.0).abs() < 0.01);

        let find_el = |cls: &str, child: bool| {
            doc.descendants(doc.root())
                .find(|&n| {
                    doc.element(n).is_some_and(|e| {
                        if child {
                            e.has_class("child")
                                && doc
                                    .get(n)
                                    .parent
                                    .and_then(|p| doc.element(p))
                                    .is_some_and(|pe| pe.has_class(cls))
                        } else {
                            e.has_class(cls)
                        }
                    })
                })
                .unwrap()
        };
        let num_child = tree.get(find_el("num", true));
        assert_eq!(num_child.line_height, LineHeight::Number(1.5));
        assert!((num_child.resolved_line_height().raw() - 30.0).abs() < 0.01);

        let len_child = tree.get(find_el("len", true));
        assert_eq!(len_child.line_height, LineHeight::Length(Pt(20.0)));
        assert!((len_child.resolved_line_height().raw() - 20.0).abs() < 0.01);

        let zero = tree.get(find_el("zero", false));
        assert!(zero.resolved_line_height().raw().is_finite());
        assert!(zero.margin.top.raw().is_finite());
        assert!((zero.resolved_line_height().raw()).abs() < 0.01);

        // `line-height: 2rem` on `<html>` resolves against `<html>`'s own `font-size: 20pt` -> `40pt`.
        let rem_lh_doc = pagedom_dom::parse_html("<html><body>x</body></html>").unwrap();
        let rem_lh_sheet =
            crate::parser::parse_stylesheet("html { font-size: 20pt; line-height: 2rem; }");
        let rem_lh_tree = resolve_styles(&rem_lh_doc, &rem_lh_sheet, PageStyle::default());
        let rem_html_id = rem_lh_doc
            .descendants(rem_lh_doc.root())
            .find(|&n| rem_lh_doc.element(n).is_some_and(|e| e.tag == "html"))
            .unwrap();
        let rem_hs = rem_lh_tree.get(rem_html_id);
        assert_eq!(rem_hs.line_height, LineHeight::Length(Pt(40.0)));
        assert!((rem_hs.resolved_line_height().raw() - 40.0).abs() < 0.01);
    }

    #[test]
    fn page_ordering_viewport_literal_vs_var_footnote_and_shorthand_resets() {
        use std::fmt::Write;
        let doc = pagedom_dom::parse_html(
            r#"<html><body><div class="bg"></div><span class="td">x</span></body></html>"#,
        )
        .unwrap();
        let mut many_mb = String::new();
        for i in 0..65 {
            let _ = write!(many_mb, "@top-left {{ content: \"m{i}\"; }}");
        }
        let css = format!(
            "
            :root {{ --m: 10mm; --fn-border: none; }}
            @page {{
                size: 200pt 100pt;
                margin: 0pt;
                border-left-width: 10vw;
                @footnote {{
                    border-block-start: var(--fn-border);
                    margin-left: 10vw;
                }}
                {many_mb}
            }}
            @page :first {{
                margin: var(--m);
                margin-top: 20mm;
            }}
            @page :blank {{
                margin: 5mm !important;
                margin: 30mm;
            }}
            .bg {{
                background-clip: content-box;
                background-origin: border-box;
                background: red;
            }}
            .td {{
                text-decoration: underline red;
                text-decoration: solid blue;
            }}
            "
        );
        let sheet = crate::parser::parse_stylesheet(&css);
        let tree = resolve_styles(&doc, &sheet, PageStyle::default());

        let p2 = tree.resolve_page(2, None, false);
        assert_eq!(
            p2.margin_box(MarginBoxKind::TopLeft)
                .unwrap()
                .style
                .content(),
            &ContentValue::Items(vec![crate::ContentItem::Literal(String::from("m64"))])
        );
        // `@page` footnote margin-left: 10vw resolves against 200pt page content width -> 20pt.
        assert!((p2.footnote_area.margin.left.raw() - 20.0).abs() < 0.01);
        assert!((p2.footnote_area.borders.top.width.raw()).abs() < 0.01);
        assert_eq!(p2.footnote_area.borders.top.style, BorderStyle::None);

        let p1 = tree.resolve_page(1, None, false);
        // `margin: var(--m)` followed by `margin-top: 20mm` must keep `margin-top: 20mm`.
        assert!((p1.page.margin.top.raw() - Pt::from_mm(20.0).raw()).abs() < 0.01);
        assert!((p1.page.margin.right.raw() - Pt::from_mm(10.0).raw()).abs() < 0.01);

        let p_blank = tree.resolve_page(2, None, true);
        assert!((p_blank.page.margin.top.raw() - Pt::from_mm(5.0).raw()).abs() < 0.01);

        let bg_id = doc
            .descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| e.has_class("bg")))
            .unwrap();
        let bg = tree.get(bg_id);
        assert_eq!(bg.background_clip(), crate::BackgroundClip::BorderBox);
        assert_eq!(bg.background_origin(), crate::BackgroundOrigin::PaddingBox);

        let td_id = doc
            .descendants(doc.root())
            .find(|&n| doc.element(n).is_some_and(|e| e.has_class("td")))
            .unwrap();
        let td = tree.get(td_id);
        assert!(td.text_decoration.line.is_none());
    }
}
