//! Inline formatting context (IFC) shaping and line-breaking via `parley` + `fontique`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use pagedom_css::{
    Color, ComputedStyle, CounterStyle, Direction, FontStyle as CssFontStyle, Hyphens,
    LeaderPattern, NumericFigure, NumericFraction, NumericSpacing, Overflow,
    OverflowWrap as CssOverflowWrap, Pt, TabSize, TextAlign, TextAlignLast, TextDecoration,
    TextDecorationStyle, TextDecorationThickness, TextIndent, TextOverflow, TextShadow,
    TextTransform, TextUnderlineOffset, UnicodeBidi, VerticalAlign, Visibility, WhiteSpace,
    WordBreak as CssWordBreak,
};
use parley::setting::{FontFeature, FontVariation, Tag};
use parley::style::{FontFeatures, FontVariations};
use parley::{
    Alignment, AlignmentOptions, BaseDirection, FontContext as ParleyFontContext, FontFamily,
    FontFamilyName, FontStyle as ParleyFontStyle, FontWeight, GenericFamily, IndentOptions,
    Language, Layout, LayoutContext, LineHeight, OverflowWrap as ParleyOverflowWrap, TextStyle,
    TextWrapMode, WhiteSpaceCollapse, WordBreak as ParleyWordBreak,
};

use crate::book::{FootnoteItem, eval_footnote_pseudo_text};
use crate::floats::FloatSpace;
use crate::hyphenation::{HyphensMode, SOFT_HYPHEN, split_at_best_hyphen, strip_soft_hyphens};
use crate::{
    FontRef, RunDecorationLine, RunDecorations, ShapedGlyph, ShapedGlyphRun, ShapedLine,
    StructNodeId,
};

/// One propagating decoration specification inherited across inline descendants.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DecorationSpec {
    pub style: TextDecorationStyle,
    pub color: Color,
    pub thickness: TextDecorationThickness,
}

/// Active text-decoration lines accumulated from ancestors + current element.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct ActiveDecorations {
    pub underline: Option<DecorationSpec>,
    pub overline: Option<DecorationSpec>,
    pub line_through: Option<DecorationSpec>,
    pub underline_offset: TextUnderlineOffset,
}

impl ActiveDecorations {
    #[must_use]
    pub(crate) const fn is_empty(self) -> bool {
        self.underline.is_none() && self.overline.is_none() && self.line_through.is_none()
    }

    /// Merges an element's own [`TextDecoration`] onto active ancestor decorations,
    /// binding `currentColor` to `elem_color` per CSS Text Decoration Level 3.
    #[must_use]
    pub(crate) fn merge_with(self, dec: TextDecoration, elem_color: Color, opacity: f32) -> Self {
        if dec.line.is_none() {
            return self;
        }
        let color = apply_alpha_scale(dec.color.unwrap_or(elem_color), opacity);
        let spec = DecorationSpec {
            style: dec.style,
            color,
            thickness: dec.thickness,
        };
        Self {
            underline: if dec.line.underline {
                Some(spec)
            } else {
                self.underline
            },
            overline: if dec.line.overline {
                Some(spec)
            } else {
                self.overline
            },
            line_through: if dec.line.line_through {
                Some(spec)
            } else {
                self.line_through
            },
            underline_offset: self.underline_offset,
        }
    }

    /// Attaches CSS `text-underline-offset` to active decorations.
    #[must_use]
    pub(crate) const fn with_underline_offset(mut self, offset: TextUnderlineOffset) -> Self {
        self.underline_offset = offset;
        self
    }
}

fn expand_tabs_with_col(text: &str, tab_size: TabSize, font_size: Pt, col: &mut usize) -> String {
    let stop_cols = match tab_size {
        TabSize::Number(n) => {
            if !n.is_finite() || n <= 0.0 {
                return text.replace('\t', "");
            }
            n.round() as usize
        }
        TabSize::Length(pt) => {
            let space_w = (font_size.raw() * 0.5).max(1.0);
            let cols = (pt.raw() / space_w).round();
            if !cols.is_finite() || cols <= 0.0 {
                return text.replace('\t', "");
            }
            cols as usize
        }
    };
    if stop_cols == 0 {
        return text.replace('\t', "");
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\t' {
            let spaces = stop_cols - (*col % stop_cols);
            for _ in 0..spaces {
                out.push(' ');
            }
            *col += spaces;
        } else if ch == '\n' || ch == '\r' {
            out.push(ch);
            *col = 0;
        } else {
            out.push(ch);
            *col += 1;
        }
    }
    out
}

fn advance_tab_col(text: &str, col: &mut usize) {
    for ch in text.chars() {
        if ch == '\n' || ch == '\r' {
            *col = 0;
        } else {
            *col += 1;
        }
    }
}

#[allow(clippy::too_many_lines)]
fn apply_text_align_last(
    entries: &mut [ShapedLineEntry],
    forced_break_lines: &[bool],
    align_last: TextAlignLast,
    direction: Direction,
    wrap_width: f32,
    text_indent: f32,
) {
    let resolved = match align_last {
        TextAlignLast::Auto => return,
        TextAlignLast::Start => {
            if direction == Direction::Rtl {
                TextAlign::Right
            } else {
                TextAlign::Left
            }
        }
        TextAlignLast::End => {
            if direction == Direction::Rtl {
                TextAlign::Left
            } else {
                TextAlign::Right
            }
        }
        TextAlignLast::Left => TextAlign::Left,
        TextAlignLast::Right => TextAlign::Right,
        TextAlignLast::Center => TextAlign::Center,
        TextAlignLast::Justify => TextAlign::Justify,
    };

    let len = entries.len();
    for (idx, entry) in entries.iter_mut().enumerate() {
        let is_last = idx + 1 == len;
        let is_forced_break = forced_break_lines.get(idx).copied().unwrap_or(false);
        if !is_last && !is_forced_break {
            continue;
        }
        if entry.line.runs.is_empty() {
            continue;
        }
        let line_origin_x = if idx == 0 { text_indent } else { 0.0 };
        let avail_w = (wrap_width - line_origin_x).max(0.0);

        let min_x = entry
            .line
            .runs
            .iter()
            .map(|r| r.x_offset.raw())
            .fold(f32::INFINITY, f32::min);
        let max_x = entry
            .line
            .runs
            .iter()
            .map(|r| {
                let adv: f32 = r.glyphs.iter().map(|g| g.x_advance).sum();
                r.x_offset.raw() + adv
            })
            .fold(f32::NEG_INFINITY, f32::max);
        let line_w = (max_x - min_x).max(0.0);
        let free = (avail_w - line_w).max(0.0);

        let target_x = match resolved {
            TextAlign::Left | TextAlign::Start => line_origin_x,
            TextAlign::Right | TextAlign::End => line_origin_x + free,
            TextAlign::Center => line_origin_x + free * 0.5,
            TextAlign::Justify => {
                // First align the line's left edge to `line_origin_x`.
                let shift = line_origin_x - min_x;
                if shift.abs() > 1e-3 {
                    for run in &mut entry.line.runs {
                        run.x_offset = Pt(run.x_offset.raw() + shift);
                    }
                }
                if free > 0.5 {
                    // Find actual interior space glyphs (excluding any trailing space on the line).
                    let mut last_non_space: Option<(usize, usize)> = None;
                    for (ri, run) in entry.line.runs.iter().enumerate() {
                        for (gi, g) in run.glyphs.iter().enumerate() {
                            let is_space =
                                run.text.get(g.text_range.clone()).is_some_and(|s| s == " ");
                            if !is_space {
                                last_non_space = Some((ri, gi));
                            }
                        }
                    }
                    let mut space_positions: Vec<(usize, usize)> = Vec::new();
                    if let Some((last_ri, last_gi)) = last_non_space {
                        for (ri, run) in entry.line.runs.iter().enumerate() {
                            for (gi, g) in run.glyphs.iter().enumerate() {
                                if ri > last_ri || (ri == last_ri && gi >= last_gi) {
                                    break;
                                }
                                if run.text.get(g.text_range.clone()).is_some_and(|s| s == " ") {
                                    space_positions.push((ri, gi));
                                }
                            }
                        }
                    }
                    if !space_positions.is_empty() {
                        let extra = free / (space_positions.len() as f32);
                        let mut cum_extra = 0.0_f32;
                        let mut sp_idx = 0_usize;
                        for (ri, run) in entry.line.runs.iter_mut().enumerate() {
                            run.x_offset = Pt(run.x_offset.raw() + cum_extra);
                            let mut run_added = 0.0_f32;
                            for (gi, g) in run.glyphs.iter_mut().enumerate() {
                                if sp_idx < space_positions.len()
                                    && space_positions[sp_idx] == (ri, gi)
                                {
                                    g.x_advance += extra;
                                    run_added += extra;
                                    sp_idx += 1;
                                }
                            }
                            if run_added > 0.0 {
                                run.advance = Pt(run.advance.raw() + run_added);
                                cum_extra += run_added;
                            }
                        }
                    }
                }
                continue;
            }
        };

        let delta = target_x - min_x;
        if delta.abs() > 1e-3 {
            for run in &mut entry.line.runs {
                run.x_offset = Pt(run.x_offset.raw() + delta);
            }
        }
    }
}

fn apply_alpha_scale(color: Color, scale: f32) -> Color {
    if scale >= 1.0 {
        return color;
    }
    let a = (f32::from(color.a) * scale.clamp(0.0, 1.0)).round() as u8;
    Color::rgba(color.r, color.g, color.b, a)
}

fn apply_cmyk_alpha_scale(
    cmyk: Option<pagedom_css::CmykColor>,
    scale: f32,
) -> Option<pagedom_css::CmykColor> {
    if scale >= 1.0 {
        return cmyk;
    }
    let clamped = scale.clamp(0.0, 1.0);
    cmyk.map(|c| pagedom_css::CmykColor::with_alpha(c.c, c.m, c.y, c.k, c.a * clamped))
}

fn cmyk_to_bits(cmyk: Option<pagedom_css::CmykColor>) -> Option<[u32; 5]> {
    let norm = |v: f32| {
        if v == 0.0 {
            0.0_f32.to_bits()
        } else {
            v.to_bits()
        }
    };
    cmyk.map(|c| [norm(c.c), norm(c.m), norm(c.y), norm(c.k), norm(c.a)])
}

fn bits_to_cmyk(bits: Option<[u32; 5]>) -> Option<pagedom_css::CmykColor> {
    bits.map(|b| pagedom_css::CmykColor {
        c: f32::from_bits(b[0]),
        m: f32::from_bits(b[1]),
        y: f32::from_bits(b[2]),
        k: f32::from_bits(b[3]),
        a: f32::from_bits(b[4]),
    })
}

/// Brush payload attached to `parley` style spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextBrush {
    pub color: Color,
    /// Normalized IEEE-754 bit patterns `[c, m, y, k, a]` when authored via `device-cmyk(...)`.
    pub cmyk_color: Option<[u32; 5]>,
    /// `0` = no link; `n >= 1` indexes `link_table[n - 1]`.
    pub link_id: u32,
    /// `0` = no decorations; `n >= 1` indexes `decorations_table[n - 1]`.
    pub decorations_id: u32,
    /// `0` = no text-shadow; `n >= 1` indexes `text_shadows_table[n - 1]`.
    pub text_shadows_id: u32,
    /// Whether this span is visually painted (`false` for `visibility: hidden`).
    pub visible: bool,
    /// Inline vertical alignment (`super` / `sub` baseline shift).
    pub vertical_align: VerticalAlign,
    /// `0` = normal text; `n >= 1` indexes `footnotes_table[n - 1]`.
    pub footnote_id: u32,
    pub struct_node: Option<StructNodeId>,
    pub link_struct_node: Option<StructNodeId>,
}

impl Default for TextBrush {
    fn default() -> Self {
        Self {
            color: Color::BLACK,
            cmyk_color: None,
            link_id: 0,
            decorations_id: 0,
            text_shadows_id: 0,
            visible: true,
            vertical_align: VerticalAlign::Baseline,
            footnote_id: 0,
            struct_node: None,
            link_struct_node: None,
        }
    }
}

/// An item in a block's inline formatting context.
#[derive(Debug, Clone)]
pub(crate) enum InlineItem {
    /// A literal text run styled with its owning element's [`ComputedStyle`].
    Text {
        text: String,
        style: Arc<ComputedStyle>,
        preserve_whitespace: bool,
        decorations: ActiveDecorations,
        inline_opacity: f32,
        link_href: Option<String>,
        struct_node: Option<StructNodeId>,
        link_struct_node: Option<StructNodeId>,
    },
    /// An explicit `<br>` hard line break.
    LineBreak { style: Arc<ComputedStyle> },
    /// A deferred CSS GCPM `target-counter()` reference resolved in Phase 2.
    TargetCounter {
        target_anchor: String,
        counter: String,
        counter_style: CounterStyle,
        custom_style: Option<String>,
        style: Arc<ComputedStyle>,
        decorations: ActiveDecorations,
        inline_opacity: f32,
        link_href: Option<String>,
        struct_node: Option<StructNodeId>,
        link_struct_node: Option<StructNodeId>,
    },
    /// A deferred CSS GCPM `leader(<pattern>)` expanded in Phase 2.
    Leader {
        pattern: LeaderPattern,
        style: Arc<ComputedStyle>,
        decorations: ActiveDecorations,
        inline_opacity: f32,
        link_href: Option<String>,
        struct_node: Option<StructNodeId>,
        link_struct_node: Option<StructNodeId>,
    },
    /// A CSS GCPM `float: footnote` inline call marker + deferred footnote body.
    FootnoteCall(Box<FootnoteItem>),
    /// A synthesized inline list marker (`list-style-position: inside`) with an ASCII fallback
    /// used when the resolved font lacks coverage for the primary Unicode bullet glyph.
    ListMarker {
        text: &'static str,
        fallback: &'static str,
        style: Arc<ComputedStyle>,
        struct_node: Option<StructNodeId>,
    },
}

/// Cached shaped glyph sequence for an inserted hyphen (`-`) or ellipsis (`…` / `...`).
#[derive(Debug, Clone)]
struct SpecialGlyph {
    text: &'static str,
    font: FontRef,
    font_size: Pt,
    advance: f32,
    glyphs: Vec<ShapedGlyph>,
}

/// A shaped (pre-line-break) inline formatting context that can report its
/// intrinsic `(min_content, max_content)` widths and then break lines at a
/// resolved width without repeating OpenType shaping.
pub(crate) struct PreparedInline {
    layout: Layout<TextBrush>,
    text: String,
    link_table: Vec<String>,
    decorations_table: Vec<ActiveDecorations>,
    text_shadows_table: Vec<Vec<TextShadow>>,
    footnotes_table: Vec<FootnoteItem>,
    text_indent: TextIndent,
    block_hyphens: Hyphens,
    block_lang: Option<Arc<str>>,
    block_text_align: TextAlign,
    block_text_align_last: TextAlignLast,
    block_direction: Direction,
    block_text_overflow: TextOverflow,
    block_text_wrap_style: pagedom_css::TextWrapStyle,
    block_line_clamp: Option<u32>,
    block_overflow_clips: bool,
    block_wraps: bool,
    block_font_size: Pt,
    /// Byte offsets inside the soft-hyphen-stripped `self.text` where `\u{00AD}` occurred.
    soft_hyphen_positions: Vec<usize>,
    hyphen_glyph: Option<SpecialGlyph>,
    ellipsis_glyph: Option<SpecialGlyph>,
    empty: bool,
}

/// A shaped line paired with any `float: footnote` items referenced on that line.
#[derive(Debug, Clone)]
pub(crate) struct ShapedLineEntry {
    pub line: ShapedLine,
    pub footnotes: Vec<FootnoteItem>,
}

/// A shaped line broken around active page floats with its resolved horizontal band.
#[derive(Debug, Clone)]
pub(crate) struct FloatWrappedLine {
    pub line: ShapedLine,
    pub footnotes: Vec<FootnoteItem>,
    pub band_x: Pt,
    pub band_w: Pt,
    pub extra_y_drop: f32,
}

/// Threshold above which inline link/decoration/shadow deduplication upgrades from linear
/// scan to a hash index so large inline blocks stay O(1) amortized.
const INLINE_TABLE_LINEAR_LIMIT: usize = 8;

#[inline]
fn fnv_mix_u32(mut h: u64, v: u32) -> u64 {
    for b in v.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[inline]
fn canonical_f32_bits(v: f32) -> u32 {
    if v == 0.0 { 0 } else { v.to_bits() }
}

fn hash_decoration_spec(mut h: u64, spec: Option<DecorationSpec>) -> u64 {
    let Some(s) = spec else {
        return fnv_mix_u32(h, 0);
    };
    h = fnv_mix_u32(h, 1);
    let style_tag = match s.style {
        TextDecorationStyle::Solid => 1,
        TextDecorationStyle::Double => 2,
        TextDecorationStyle::Dotted => 3,
        TextDecorationStyle::Dashed => 4,
        TextDecorationStyle::Wavy => 5,
    };
    h = fnv_mix_u32(h, style_tag);
    h = fnv_mix_u32(
        h,
        u32::from_le_bytes([s.color.r, s.color.g, s.color.b, s.color.a]),
    );
    match s.thickness {
        TextDecorationThickness::Auto => fnv_mix_u32(h, 10),
        TextDecorationThickness::FromFont => fnv_mix_u32(h, 11),
        TextDecorationThickness::Length(pt) => {
            fnv_mix_u32(fnv_mix_u32(h, 12), canonical_f32_bits(pt.raw()))
        }
        TextDecorationThickness::Percent(pct) => {
            fnv_mix_u32(fnv_mix_u32(h, 13), canonical_f32_bits(pct))
        }
    }
}

fn hash_active_decorations(d: &ActiveDecorations) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    h = hash_decoration_spec(h, d.underline);
    h = hash_decoration_spec(h, d.overline);
    h = hash_decoration_spec(h, d.line_through);
    match d.underline_offset {
        TextUnderlineOffset::Auto => fnv_mix_u32(h, 20),
        TextUnderlineOffset::Length(pt) => {
            fnv_mix_u32(fnv_mix_u32(h, 21), canonical_f32_bits(pt.raw()))
        }
        TextUnderlineOffset::Percent(pct) => {
            fnv_mix_u32(fnv_mix_u32(h, 22), canonical_f32_bits(pct))
        }
    }
}

fn hash_text_shadows(shadows: &[TextShadow]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    h = fnv_mix_u32(h, u32::try_from(shadows.len()).unwrap_or(u32::MAX));
    for s in shadows {
        h = fnv_mix_u32(h, canonical_f32_bits(s.offset_x.raw()));
        h = fnv_mix_u32(h, canonical_f32_bits(s.offset_y.raw()));
        h = fnv_mix_u32(h, canonical_f32_bits(s.blur_radius.raw()));
        if let Some(c) = s.color {
            h = fnv_mix_u32(h, 1);
            h = fnv_mix_u32(h, u32::from_le_bytes([c.r, c.g, c.b, c.a]));
        } else {
            h = fnv_mix_u32(h, 0);
        }
    }
    h
}

fn intern_inline_link<'a>(
    href_opt: Option<&'a str>,
    table: &mut Vec<String>,
    first: &mut [&'a str; INLINE_TABLE_LINEAR_LIMIT],
    index: &mut Option<HashMap<&'a str, u32>>,
) -> u32 {
    let Some(s) = href_opt else {
        return 0;
    };
    if table.last().is_some_and(|last| last == s) {
        return u32::try_from(table.len()).unwrap_or(0);
    }
    if let Some(map) = index.as_mut() {
        if let Some(&id) = map.get(s) {
            return id;
        }
        table.push(s.to_owned());
        let id = u32::try_from(table.len()).unwrap_or(0);
        map.insert(s, id);
        return id;
    }
    let prefix = table.len().saturating_sub(1);
    if let Some(pos) = table[..prefix].iter().position(|h| h == s) {
        return u32::try_from(pos + 1).unwrap_or(0);
    }
    let idx = table.len();
    table.push(s.to_owned());
    let id = u32::try_from(table.len()).unwrap_or(0);
    if idx < INLINE_TABLE_LINEAR_LIMIT {
        first[idx] = s;
    } else {
        let mut map = HashMap::with_capacity(INLINE_TABLE_LINEAR_LIMIT * 2);
        for (i, &entry) in first.iter().enumerate() {
            map.insert(entry, u32::try_from(i + 1).unwrap_or(0));
        }
        map.insert(s, id);
        *index = Some(map);
    }
    id
}

fn intern_inline_decorations(
    decorations: &ActiveDecorations,
    table: &mut Vec<ActiveDecorations>,
    index: &mut Option<HashMap<u64, Vec<u32>>>,
) -> u32 {
    if decorations.is_empty() {
        return 0;
    }
    if table.last().is_some_and(|last| last == decorations) {
        return u32::try_from(table.len()).unwrap_or(0);
    }
    if let Some(map) = index.as_mut() {
        let h = hash_active_decorations(decorations);
        let bucket = map.entry(h).or_default();
        for &id in bucket.iter() {
            if table.get((id - 1) as usize) == Some(decorations) {
                return id;
            }
        }
        table.push(*decorations);
        let id = u32::try_from(table.len()).unwrap_or(0);
        bucket.push(id);
        return id;
    }
    let prefix = table.len().saturating_sub(1);
    if let Some(pos) = table[..prefix].iter().position(|d| d == decorations) {
        return u32::try_from(pos + 1).unwrap_or(0);
    }
    table.push(*decorations);
    let id = u32::try_from(table.len()).unwrap_or(0);
    if table.len() > INLINE_TABLE_LINEAR_LIMIT {
        let mut map: HashMap<u64, Vec<u32>> = HashMap::with_capacity(table.len() * 2);
        for (i, d) in table.iter().enumerate() {
            map.entry(hash_active_decorations(d))
                .or_default()
                .push(u32::try_from(i + 1).unwrap_or(0));
        }
        *index = Some(map);
    }
    id
}

fn intern_inline_shadows(
    shadows: &[TextShadow],
    table: &mut Vec<Vec<TextShadow>>,
    index: &mut Option<HashMap<u64, Vec<u32>>>,
) -> u32 {
    if shadows.is_empty() {
        return 0;
    }
    if table.last().is_some_and(|last| last.as_slice() == shadows) {
        return u32::try_from(table.len()).unwrap_or(0);
    }
    if let Some(map) = index.as_mut() {
        let h = hash_text_shadows(shadows);
        let bucket = map.entry(h).or_default();
        for &id in bucket.iter() {
            if table
                .get((id - 1) as usize)
                .is_some_and(|s| s.as_slice() == shadows)
            {
                return id;
            }
        }
        table.push(shadows.to_vec());
        let id = u32::try_from(table.len()).unwrap_or(0);
        bucket.push(id);
        return id;
    }
    let prefix = table.len().saturating_sub(1);
    if let Some(pos) = table[..prefix].iter().position(|s| s.as_slice() == shadows) {
        return u32::try_from(pos + 1).unwrap_or(0);
    }
    table.push(shadows.to_vec());
    let id = u32::try_from(table.len()).unwrap_or(0);
    if table.len() > INLINE_TABLE_LINEAR_LIMIT {
        let mut map: HashMap<u64, Vec<u32>> = HashMap::with_capacity(table.len() * 2);
        for (i, s) in table.iter().enumerate() {
            map.entry(hash_text_shadows(s))
                .or_default()
                .push(u32::try_from(i + 1).unwrap_or(0));
        }
        *index = Some(map);
    }
    id
}

impl PreparedInline {
    /// Shapes `items` once into a reusable `parley::Layout`.
    pub(crate) fn prepare(
        items: &[InlineItem],
        block_style: &ComputedStyle,
        font_cx: &mut ParleyFontContext,
        layout_cx: &mut LayoutContext<TextBrush>,
    ) -> Self {
        Self::prepare_with_indent(items, block_style, true, font_cx, layout_cx)
    }

    /// Shapes `items` once into a reusable `parley::Layout`, optionally applying `block_style.text_indent`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn prepare_with_indent<'a>(
        items: &'a [InlineItem],
        block_style: &ComputedStyle,
        apply_text_indent: bool,
        font_cx: &mut ParleyFontContext,
        layout_cx: &mut LayoutContext<TextBrush>,
    ) -> Self {
        let text_indent = if apply_text_indent {
            block_style.text_indent().clone()
        } else {
            TextIndent::default()
        };
        let block_overflow_clips =
            matches!(block_style.overflow_x, Overflow::Hidden | Overflow::Clip);
        let block_wraps = block_style.white_space.wraps()
            && block_style.text_wrap_mode != pagedom_css::TextWrapMode::NoWrap;

        if items.is_empty() {
            return Self {
                layout: Layout::new(),
                text: String::new(),
                link_table: Vec::new(),
                decorations_table: Vec::new(),
                text_shadows_table: Vec::new(),
                footnotes_table: Vec::new(),
                text_indent,
                block_hyphens: block_style.hyphens,
                block_lang: block_style.lang_arc(),
                block_text_align: block_style.text_align,
                block_text_align_last: block_style.text_align_last,
                block_direction: block_style.direction,
                block_text_overflow: block_style.text_overflow,
                block_text_wrap_style: block_style.text_wrap_style,
                block_line_clamp: block_style.line_clamp(),
                block_overflow_clips,
                block_wraps,
                block_font_size: block_style.font_size,
                soft_hyphen_positions: Vec::new(),
                hyphen_glyph: None,
                ellipsis_glyph: None,
                empty: true,
            };
        }

        let base_dir =
            if block_style.dir_auto() || block_style.unicode_bidi == UnicodeBidi::Plaintext {
                BaseDirection::Auto
            } else if block_style.direction == Direction::Rtl {
                BaseDirection::Rtl
            } else {
                BaseDirection::Ltr
            };

        let mut link_table: Vec<String> = Vec::new();
        let mut decorations_table: Vec<ActiveDecorations> = Vec::new();
        let mut text_shadows_table: Vec<Vec<TextShadow>> = Vec::new();
        let mut footnotes_table: Vec<FootnoteItem> = Vec::new();
        let mut soft_hyphen_positions: Vec<usize> = Vec::new();

        // Fast path for single-text-item blocks (the overwhelming majority of table cells,
        // paragraphs, and headings) whose font/strut metrics match the enclosing block style:
        // resolve the text style once as the root style instead of twice (root + child span).
        let (mut layout, text, any_preserved, raw_text_for_shy) = if let [
            InlineItem::Text {
                text,
                style,
                preserve_whitespace,
                decorations,
                inline_opacity,
                link_href,
                struct_node,
                link_struct_node,
            },
        ] = items
            && style.font_size.raw().to_bits() == block_style.font_size.raw().to_bits()
            && style.line_height.eq_bits(block_style.line_height)
            && style.font_weight == block_style.font_weight
            && style.font_style == block_style.font_style
            && style.font_family == block_style.font_family
        {
            let any_preserved = *preserve_whitespace || style.white_space.preserves_spaces();
            if text.is_empty() {
                (Layout::new(), String::new(), any_preserved, None)
            } else {
                let transformed = apply_text_transform(text, style.text_transform);
                let tab_expanded = if any_preserved && transformed.contains('\t') {
                    let mut col = 0_usize;
                    Cow::Owned(expand_tabs_with_col(
                        &transformed,
                        style.tab_size(),
                        style.font_size,
                        &mut col,
                    ))
                } else {
                    transformed
                };
                let bidi_wrapped = apply_inline_bidi_controls(&tab_expanded, style, block_style);
                let has_shy = style.hyphens != Hyphens::None && bidi_wrapped.contains(SOFT_HYPHEN);
                let clean_text = if bidi_wrapped.contains(SOFT_HYPHEN) {
                    let mut stripped = String::with_capacity(bidi_wrapped.len());
                    for ch in bidi_wrapped.chars() {
                        if ch == SOFT_HYPHEN {
                            if has_shy {
                                soft_hyphen_positions.push(stripped.len());
                            }
                        } else {
                            stripped.push(ch);
                        }
                    }
                    Cow::Owned(stripped)
                } else {
                    bidi_wrapped
                };
                if clean_text.is_empty() {
                    (Layout::new(), String::new(), any_preserved, None)
                } else {
                    let link_id = if let Some(href) = link_href {
                        link_table.push(href.clone());
                        1
                    } else {
                        0
                    };
                    let decorations_id = if decorations.is_empty() {
                        0
                    } else {
                        decorations_table
                            .push(decorations.with_underline_offset(style.text_underline_offset()));
                        1
                    };
                    let text_shadows_id = if style.text_shadows().is_empty() {
                        0
                    } else {
                        text_shadows_table.push(style.text_shadows().to_vec());
                        1
                    };
                    let families = to_parley_families(&style.font_family);
                    let features = build_font_features(style);
                    let variations = build_font_variations(style);
                    let root_text_style = make_text_style(
                        style,
                        &families,
                        &features,
                        &variations,
                        *preserve_whitespace,
                        link_id,
                        decorations_id,
                        text_shadows_id,
                        0,
                        *inline_opacity,
                        *struct_node,
                        *link_struct_node,
                    );
                    let mut builder = layout_cx.tree_builder(font_cx, 1.0, false, &root_text_style);
                    builder.set_base_direction(base_dir);
                    builder.push_text(&clean_text);
                    let (layout, built_text) = builder.build();
                    let raw = has_shy.then(|| clean_text.into_owned());
                    (layout, built_text, any_preserved, raw)
                }
            }
        } else {
            let mut resolved_markers: Vec<&'static str> = Vec::new();
            for item in items {
                if let InlineItem::ListMarker {
                    text,
                    fallback,
                    style,
                    ..
                } = item
                {
                    let probe = text.trim_end();
                    let chosen = if font_covers_text(style, probe, font_cx, layout_cx) {
                        *text
                    } else {
                        *fallback
                    };
                    resolved_markers.push(chosen);
                }
            }
            let mut marker_idx = 0usize;
            let mut tab_col = 0usize;

            let root_families = to_parley_families(&block_style.font_family);
            let root_features = build_font_features(block_style);
            let root_variations = build_font_variations(block_style);
            let root_text_style = make_text_style(
                block_style,
                &root_families,
                &root_features,
                &root_variations,
                false,
                0,
                0,
                0,
                0,
                1.0,
                None,
                None,
            );

            // `scale = 1.0`, `quantize = false`: PDF output is vector-space points, not pixel-snapped.
            let mut builder = layout_cx.tree_builder(font_cx, 1.0, false, &root_text_style);
            builder.set_base_direction(base_dir);
            let has_shy_items = items.iter().any(|item| match item {
                InlineItem::Text { text, style, .. } => {
                    style.hyphens != Hyphens::None && text.contains(SOFT_HYPHEN)
                }
                _ => false,
            });
            let mut raw_text_for_shy = has_shy_items.then(String::new);
            let mut any_preserved = false;

            let mut link_first: [&'a str; INLINE_TABLE_LINEAR_LIMIT] =
                [""; INLINE_TABLE_LINEAR_LIMIT];
            let mut link_index: Option<HashMap<&'a str, u32>> = None;
            let mut dec_index: Option<HashMap<u64, Vec<u32>>> = None;
            let mut shadows_index: Option<HashMap<u64, Vec<u32>>> = None;

            let mut push_link = |href_opt: &'a Option<String>| -> u32 {
                intern_inline_link(
                    href_opt.as_deref(),
                    &mut link_table,
                    &mut link_first,
                    &mut link_index,
                )
            };
            let mut push_dec = |decorations: &ActiveDecorations| -> u32 {
                intern_inline_decorations(decorations, &mut decorations_table, &mut dec_index)
            };
            let mut push_shadows = |shadows: &[TextShadow]| -> u32 {
                intern_inline_shadows(shadows, &mut text_shadows_table, &mut shadows_index)
            };

            for item in items {
                match item {
                    InlineItem::Text {
                        text,
                        style,
                        preserve_whitespace,
                        decorations,
                        inline_opacity,
                        link_href,
                        struct_node,
                        link_struct_node,
                    } => {
                        if text.is_empty() {
                            continue;
                        }
                        if *preserve_whitespace || style.white_space.preserves_spaces() {
                            any_preserved = true;
                        }
                        let link_id = push_link(link_href);
                        let decorations_id = push_dec(
                            &decorations.with_underline_offset(style.text_underline_offset()),
                        );
                        let text_shadows_id = push_shadows(style.text_shadows());
                        let families = to_parley_families(&style.font_family);
                        let features = build_font_features(style);
                        let variations = build_font_variations(style);
                        let span_style = make_text_style(
                            style,
                            &families,
                            &features,
                            &variations,
                            *preserve_whitespace,
                            link_id,
                            decorations_id,
                            text_shadows_id,
                            0,
                            *inline_opacity,
                            *struct_node,
                            *link_struct_node,
                        );
                        let transformed = apply_text_transform(text, style.text_transform);
                        let tab_expanded = if (*preserve_whitespace
                            || style.white_space.preserves_spaces())
                            && transformed.contains('\t')
                        {
                            Cow::Owned(expand_tabs_with_col(
                                &transformed,
                                style.tab_size(),
                                style.font_size,
                                &mut tab_col,
                            ))
                        } else {
                            advance_tab_col(&transformed, &mut tab_col);
                            transformed
                        };
                        let bidi_wrapped =
                            apply_inline_bidi_controls(&tab_expanded, style, block_style);
                        let raw_base = raw_text_for_shy.as_ref().map_or(0, String::len);
                        let clean_text = if bidi_wrapped.contains(SOFT_HYPHEN) {
                            let record_shy = style.hyphens != Hyphens::None;
                            let mut stripped = String::with_capacity(bidi_wrapped.len());
                            for ch in bidi_wrapped.chars() {
                                if ch == SOFT_HYPHEN {
                                    if record_shy {
                                        soft_hyphen_positions.push(raw_base + stripped.len());
                                    }
                                } else {
                                    stripped.push(ch);
                                }
                            }
                            Cow::Owned(stripped)
                        } else {
                            bidi_wrapped
                        };
                        if clean_text.is_empty() {
                            continue;
                        }
                        if let Some(ref mut raw) = raw_text_for_shy {
                            raw.push_str(&clean_text);
                        }
                        builder.push_style_span(span_style);
                        builder.push_text(&clean_text);
                        builder.pop_style_span();
                    }
                    InlineItem::LineBreak { style } => {
                        let families = to_parley_families(&style.font_family);
                        let features = build_font_features(style);
                        let variations = build_font_variations(style);
                        let mut span_style = make_text_style(
                            style,
                            &families,
                            &features,
                            &variations,
                            false,
                            0,
                            0,
                            0,
                            0,
                            1.0,
                            None,
                            None,
                        );
                        span_style.white_space_collapse = WhiteSpaceCollapse::PreserveBreaks;
                        if let Some(ref mut raw) = raw_text_for_shy {
                            raw.push('\n');
                        }
                        builder.push_style_span(span_style);
                        builder.push_text("\n");
                        builder.pop_style_span();
                        tab_col = 0;
                    }
                    InlineItem::TargetCounter {
                        style,
                        decorations,
                        inline_opacity,
                        link_href,
                        struct_node,
                        link_struct_node,
                        ..
                    } => {
                        any_preserved = true;
                        let link_id = push_link(link_href);
                        let decorations_id = push_dec(
                            &decorations.with_underline_offset(style.text_underline_offset()),
                        );
                        let text_shadows_id = push_shadows(style.text_shadows());
                        let families = to_parley_families(&style.font_family);
                        let features = build_font_features(style);
                        let variations = build_font_variations(style);
                        let span_style = make_text_style(
                            style,
                            &families,
                            &features,
                            &variations,
                            true,
                            link_id,
                            decorations_id,
                            text_shadows_id,
                            0,
                            *inline_opacity,
                            *struct_node,
                            *link_struct_node,
                        );
                        if let Some(ref mut raw) = raw_text_for_shy {
                            raw.push_str("00");
                        }
                        builder.push_style_span(span_style);
                        builder.push_text("00");
                        builder.pop_style_span();
                    }
                    InlineItem::Leader {
                        style,
                        decorations,
                        inline_opacity,
                        link_href,
                        struct_node,
                        link_struct_node,
                        ..
                    } => {
                        any_preserved = true;
                        let link_id = push_link(link_href);
                        let decorations_id = push_dec(
                            &decorations.with_underline_offset(style.text_underline_offset()),
                        );
                        let text_shadows_id = push_shadows(style.text_shadows());
                        let families = to_parley_families(&style.font_family);
                        let features = build_font_features(style);
                        let variations = build_font_variations(style);
                        let span_style = make_text_style(
                            style,
                            &families,
                            &features,
                            &variations,
                            true,
                            link_id,
                            decorations_id,
                            text_shadows_id,
                            0,
                            *inline_opacity,
                            *struct_node,
                            *link_struct_node,
                        );
                        if let Some(ref mut raw) = raw_text_for_shy {
                            raw.push(' ');
                        }
                        builder.push_style_span(span_style);
                        builder.push_text(" ");
                        builder.pop_style_span();
                    }
                    InlineItem::FootnoteCall(fn_item) => {
                        any_preserved = true;
                        footnotes_table.push((**fn_item).clone());
                        let fn_id = u32::try_from(footnotes_table.len()).unwrap_or(0);
                        let call_text = eval_footnote_pseudo_text(
                            fn_item.call_style.content(),
                            fn_item.ordinal,
                            &fn_item.counter_styles,
                        );
                        let text_shadows_id = push_shadows(fn_item.call_style.text_shadows());
                        let families = to_parley_families(&fn_item.call_style.font_family);
                        let features = build_font_features(&fn_item.call_style);
                        let variations = build_font_variations(&fn_item.call_style);
                        let span_style = make_text_style(
                            &fn_item.call_style,
                            &families,
                            &features,
                            &variations,
                            true,
                            0,
                            0,
                            text_shadows_id,
                            fn_id,
                            fn_item.call_style.opacity,
                            fn_item.struct_node,
                            None,
                        );
                        builder.push_style_span(span_style);
                        // Always emit at least a zero-width placeholder so the cluster carries `fn_id`.
                        let pushed = if call_text.is_empty() {
                            "\u{200B}"
                        } else {
                            call_text.as_str()
                        };
                        if let Some(ref mut raw) = raw_text_for_shy {
                            raw.push_str(pushed);
                        }
                        builder.push_text(pushed);
                        builder.pop_style_span();
                    }
                    InlineItem::ListMarker {
                        fallback,
                        style,
                        struct_node,
                        ..
                    } => {
                        any_preserved = true;
                        let chosen = resolved_markers
                            .get(marker_idx)
                            .copied()
                            .unwrap_or(*fallback);
                        marker_idx += 1;
                        let text_shadows_id = push_shadows(style.text_shadows());
                        let families = to_parley_families(&style.font_family);
                        let features = build_font_features(style);
                        let variations = build_font_variations(style);
                        let span_style = make_text_style(
                            style,
                            &families,
                            &features,
                            &variations,
                            true,
                            0,
                            0,
                            text_shadows_id,
                            0,
                            1.0,
                            *struct_node,
                            None,
                        );
                        builder.push_style_span(span_style);
                        if let Some(ref mut raw) = raw_text_for_shy {
                            raw.push_str(chosen);
                        }
                        builder.push_text(chosen);
                        builder.pop_style_span();
                    }
                }
            }

            let (layout, text) = builder.build();
            (layout, text, any_preserved, raw_text_for_shy)
        };
        let soft_hyphen_positions = if let Some(raw) = raw_text_for_shy {
            remap_soft_hyphen_offsets(&raw, &text, &soft_hyphen_positions)
        } else {
            soft_hyphen_positions
        };
        if text.is_empty() || (!any_preserved && text.trim().is_empty() && !text.contains('\n')) {
            return Self {
                layout,
                text,
                link_table,
                decorations_table,
                text_shadows_table,
                footnotes_table,
                text_indent,
                block_hyphens: block_style.hyphens,
                block_lang: block_style.lang_arc(),
                block_text_align: block_style.text_align,
                block_text_align_last: block_style.text_align_last,
                block_direction: block_style.direction,
                block_text_overflow: block_style.text_overflow,
                block_text_wrap_style: block_style.text_wrap_style,
                block_line_clamp: block_style.line_clamp(),
                block_overflow_clips,
                block_wraps,
                block_font_size: block_style.font_size,
                soft_hyphen_positions,
                hyphen_glyph: None,
                ellipsis_glyph: None,
                empty: true,
            };
        }

        let alignment = match block_style.text_align {
            TextAlign::Start => Alignment::Start,
            TextAlign::End => Alignment::End,
            TextAlign::Left => Alignment::Left,
            TextAlign::Right => Alignment::Right,
            TextAlign::Center => Alignment::Center,
            TextAlign::Justify => Alignment::Justify,
        };
        layout.set_alignment(alignment, AlignmentOptions::default());

        let needs_hyphen =
            block_style.hyphens == Hyphens::Auto || !soft_hyphen_positions.is_empty();
        let hyphen_glyph = if needs_hyphen {
            resolve_special_glyph(block_style, "-", font_cx, layout_cx)
        } else {
            None
        };

        let needs_ellipsis = (block_style.text_overflow == TextOverflow::Ellipsis
            && block_overflow_clips)
            || block_style.line_clamp().is_some();
        let ellipsis_glyph = if needs_ellipsis {
            resolve_ellipsis_glyph(block_style, font_cx, layout_cx)
        } else {
            None
        };

        Self {
            layout,
            text,
            link_table,
            decorations_table,
            text_shadows_table,
            footnotes_table,
            text_indent,
            block_hyphens: block_style.hyphens,
            block_lang: block_style.lang_arc(),
            block_text_align: block_style.text_align,
            block_text_align_last: block_style.text_align_last,
            block_direction: block_style.direction,
            block_text_overflow: block_style.text_overflow,
            block_text_wrap_style: block_style.text_wrap_style,
            block_line_clamp: block_style.line_clamp(),
            block_overflow_clips,
            block_wraps,
            block_font_size: block_style.font_size,
            soft_hyphen_positions,
            hyphen_glyph,
            ellipsis_glyph,
            empty: false,
        }
    }

    /// Returns `(min_content_width, max_content_width)` in PDF points.
    #[must_use]
    pub(crate) fn content_widths(&self) -> (f32, f32) {
        if self.empty {
            return (0.0, 0.0);
        }
        let cw = self.layout.calculate_content_widths();
        let extra = match &self.text_indent {
            TextIndent::Length(pt) => pt.raw().max(0.0),
            TextIndent::Percent(_) | TextIndent::Calc(_) => 0.0,
        };
        ((cw.min + extra).max(0.0), (cw.max + extra).max(0.0))
    }

    /// Breaks and aligns the already-shaped text within `max_width`.
    pub(crate) fn break_lines(&mut self, max_width: Pt) -> Vec<ShapedLine> {
        self.break_lines_with_footnotes(max_width)
            .into_iter()
            .map(|e| e.line)
            .collect()
    }

    /// Breaks and aligns the already-shaped text within `max_width`, preserving per-line footnote calls.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn break_lines_with_footnotes(&mut self, max_width: Pt) -> Vec<ShapedLineEntry> {
        if self.empty {
            return Vec::new();
        }
        let wrap_width = max_width.raw().max(1.0);
        let indent = self.text_indent.resolve(Pt(wrap_width)).raw();
        self.layout
            .set_text_indent(indent, IndentOptions::default());
        self.layout.break_all_lines(Some(wrap_width));
        let balanced_applied = if self.block_text_wrap_style == pagedom_css::TextWrapStyle::Balance
            && self.block_wraps
            && self.block_text_align != TextAlign::Justify
        {
            let natural_count = self.layout.lines().count();
            if (2..=6).contains(&natural_count) {
                let mut low = (wrap_width / natural_count as f32).max(1.0);
                let mut high = wrap_width;
                for _ in 0..12 {
                    let mid = f32::midpoint(low, high);
                    self.layout.break_all_lines(Some(mid));
                    let count = self.layout.lines().count();
                    let fits_width = self
                        .layout
                        .lines()
                        .all(|l| l.metrics().advance <= wrap_width + 0.5);
                    if count <= natural_count && fits_width {
                        high = mid;
                    } else {
                        low = mid;
                    }
                }
                self.layout
                    .set_alignment(Alignment::Left, AlignmentOptions::default());
                self.layout.break_all_lines(Some(high));
                true
            } else {
                false
            }
        } else {
            false
        };
        let mut entries = extract_shaped_lines_with_footnotes(
            &self.layout,
            &self.text,
            &self.link_table,
            &self.decorations_table,
            &self.text_shadows_table,
            &self.footnotes_table,
        );
        if balanced_applied {
            let orig_align = match self.block_text_align {
                TextAlign::Start => Alignment::Start,
                TextAlign::End => Alignment::End,
                TextAlign::Left => Alignment::Left,
                TextAlign::Right => Alignment::Right,
                TextAlign::Center => Alignment::Center,
                TextAlign::Justify => Alignment::Justify,
            };
            self.layout
                .set_alignment(orig_align, AlignmentOptions::default());
            for entry in &mut entries {
                let line_w = entry
                    .line
                    .runs
                    .iter()
                    .map(|r| r.x_offset.raw() + r.glyphs.iter().map(|g| g.x_advance).sum::<f32>())
                    .fold(0.0_f32, f32::max);
                let slack = (wrap_width - line_w).max(0.0);
                let dx = match (self.block_text_align, self.block_direction) {
                    (TextAlign::Center, _) => slack * 0.5,
                    (TextAlign::Right, _)
                    | (TextAlign::End, Direction::Ltr)
                    | (TextAlign::Start, Direction::Rtl) => slack,
                    _ => 0.0,
                };
                if dx > 0.0 {
                    for run in &mut entry.line.runs {
                        run.x_offset = Pt(run.x_offset.raw() + dx);
                    }
                }
            }
        }

        let ellipsis_active = self.block_text_overflow == TextOverflow::Ellipsis
            && self.block_overflow_clips
            && self.ellipsis_glyph.is_some();
        let hyphens_enabled =
            self.block_hyphens == Hyphens::Auto || !self.soft_hyphen_positions.is_empty();
        let suppress_hyphens = ellipsis_active && !self.block_wraps;

        let mut forced_break_lines: Vec<bool> = if self.block_text_align_last == TextAlignLast::Auto
        {
            Vec::new()
        } else {
            self.layout
                .lines()
                .map(|line| {
                    let range = line.text_range();
                    self.text
                        .get(range.start..range.end)
                        .is_some_and(|s| s.ends_with('\n'))
                })
                .collect()
        };

        if hyphens_enabled && !suppress_hyphens {
            if let Some(hyphen_glyph) = &self.hyphen_glyph {
                let mode = match self.block_hyphens {
                    Hyphens::None => HyphensMode::None,
                    Hyphens::Manual => HyphensMode::Manual,
                    Hyphens::Auto => HyphensMode::Auto,
                };
                entries = apply_hyphenation_to_lines(
                    entries,
                    &mut forced_break_lines,
                    wrap_width,
                    indent,
                    self.block_lang.as_deref(),
                    mode,
                    self.block_text_align,
                    self.block_direction,
                    self.block_font_size,
                    &self.soft_hyphen_positions,
                    &self.text,
                    hyphen_glyph,
                );
            }
        }

        if ellipsis_active {
            if let Some(ellipsis_glyph) = &self.ellipsis_glyph {
                apply_ellipsis_to_lines(&mut entries, wrap_width, ellipsis_glyph);
            }
        }

        if let Some(max_lines) = self.block_line_clamp {
            let max_n = max_lines as usize;
            if entries.len() > max_n {
                entries.truncate(max_n);
                forced_break_lines.truncate(max_n);
                if let (Some(last), Some(ellipsis_glyph)) =
                    (entries.last_mut(), self.ellipsis_glyph.as_ref())
                {
                    append_ellipsis_to_clamped_line(last, wrap_width, ellipsis_glyph);
                }
            }
        }

        if self.block_text_align_last != TextAlignLast::Auto {
            apply_text_align_last(
                &mut entries,
                &forced_break_lines,
                self.block_text_align_last,
                self.block_direction,
                wrap_width,
                indent,
            );
        }

        entries
    }

    /// Breaks lines progressively against variable-width horizontal bands carved out by active floats.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn break_lines_around_floats(
        &mut self,
        content_x: Pt,
        content_width: Pt,
        start_y: f32,
        page_content_h: f32,
        floats: &FloatSpace,
        block_style: &ComputedStyle,
    ) -> Vec<FloatWrappedLine> {
        if self.empty {
            return Vec::new();
        }
        let full_w = content_width.raw().max(1.0);
        let indent = self.text_indent.resolve(Pt(full_w)).raw();
        self.layout
            .set_text_indent(indent, IndentOptions::default());
        // Keep left-aligned inside parley so we can apply per-line alignment within each line's own band.
        self.layout
            .set_alignment(Alignment::Left, AlignmentOptions::default());

        let est_line_h = block_style.resolved_line_height().raw().max(1.0);
        let min_usable_w = (block_style.font_size.raw() * 1.5).max(12.0).min(full_w);

        let mut y = start_y;
        let mut line_meta: Vec<(f32, f32, f32)> = Vec::new();
        let mut breaker = self.layout.break_lines();
        breaker.state_mut().set_layout_max_advance(full_w);

        loop {
            let (band_x, band_w, drop_y) =
                if y < page_content_h - 0.05 && floats.has_active_below(y) {
                    let mut extra_drop = 0.0_f32;
                    loop {
                        let (bx, bw) =
                            floats.available_band(y, y + est_line_h, content_x.raw(), full_w);
                        if bw >= min_usable_w || (bw - full_w).abs() < 0.05 {
                            break (bx, bw.max(1.0), extra_drop);
                        }
                        if let Some(next_y) = floats.next_drop_y(y) {
                            extra_drop += next_y - y;
                            y = next_y;
                        } else {
                            break (content_x.raw(), full_w, extra_drop);
                        }
                    }
                } else {
                    (content_x.raw(), full_w, 0.0)
                };

            breaker.state_mut().set_line_max_advance(band_w);
            match breaker.break_next() {
                Some(parley::YieldData::LineBreak(data)) => {
                    let line_h = data.metrics.line_height.max(0.0);
                    line_meta.push((band_x, band_w, drop_y));
                    y += line_h;
                }
                Some(_) => {}
                None => break,
            }
        }
        breaker.finish();

        let lines = extract_shaped_lines_with_footnotes(
            &self.layout,
            &self.text,
            &self.link_table,
            &self.decorations_table,
            &self.text_shadows_table,
            &self.footnotes_table,
        );

        let is_rtl = self.layout.is_rtl();
        lines
            .into_iter()
            .zip(line_meta)
            .map(|(mut entry, (band_x, band_w, extra_y_drop))| {
                let effective_align = match block_style.text_align {
                    TextAlign::Start => {
                        if is_rtl {
                            TextAlign::Right
                        } else {
                            TextAlign::Left
                        }
                    }
                    TextAlign::End => {
                        if is_rtl {
                            TextAlign::Left
                        } else {
                            TextAlign::Right
                        }
                    }
                    other => other,
                };
                let shift = match effective_align {
                    TextAlign::Right | TextAlign::Center => {
                        let max_end = entry
                            .line
                            .runs
                            .iter()
                            .map(|r| r.x_offset.raw() + r.advance.raw())
                            .fold(0.0_f32, f32::max);
                        let slack = (band_w - max_end).max(0.0);
                        if effective_align == TextAlign::Center {
                            slack * 0.5
                        } else {
                            slack
                        }
                    }
                    TextAlign::Left | TextAlign::Justify | TextAlign::Start | TextAlign::End => 0.0,
                };
                if shift > 0.0 {
                    for run in &mut entry.line.runs {
                        run.x_offset = Pt(run.x_offset.raw() + shift);
                    }
                }
                FloatWrappedLine {
                    line: entry.line,
                    footnotes: entry.footnotes,
                    band_x: Pt(band_x),
                    band_w: Pt(band_w),
                    extra_y_drop,
                }
            })
            .collect()
    }
}

fn apply_inline_bidi_controls<'a>(
    text: &'a str,
    style: &ComputedStyle,
    block_style: &ComputedStyle,
) -> Cow<'a, str> {
    let (prefix, suffix) = match style.unicode_bidi {
        UnicodeBidi::Normal => {
            if style.direction == block_style.direction {
                return Cow::Borrowed(text);
            }
            match style.direction {
                Direction::Ltr => ("\u{2066}", "\u{2069}"),
                Direction::Rtl => ("\u{2067}", "\u{2069}"),
            }
        }
        UnicodeBidi::Isolate => {
            if style.dir_auto() {
                ("\u{2068}", "\u{2069}")
            } else if style.direction == block_style.direction
                && block_style.unicode_bidi == UnicodeBidi::Isolate
                && !block_style.dir_auto()
            {
                // Avoid redundant isolate markers when text inherits the block's own `dir="..."`.
                return Cow::Borrowed(text);
            } else {
                match style.direction {
                    Direction::Ltr => ("\u{2066}", "\u{2069}"),
                    Direction::Rtl => ("\u{2067}", "\u{2069}"),
                }
            }
        }
        UnicodeBidi::Embed => match style.direction {
            Direction::Ltr => ("\u{202A}", "\u{202C}"),
            Direction::Rtl => ("\u{202B}", "\u{202C}"),
        },
        UnicodeBidi::BidiOverride => match style.direction {
            Direction::Ltr => ("\u{202D}", "\u{202C}"),
            Direction::Rtl => ("\u{202E}", "\u{202C}"),
        },
        UnicodeBidi::IsolateOverride => match style.direction {
            Direction::Ltr => ("\u{2066}\u{202D}", "\u{202C}\u{2069}"),
            Direction::Rtl => ("\u{2067}\u{202E}", "\u{202C}\u{2069}"),
        },
        UnicodeBidi::Plaintext => ("\u{2068}", "\u{2069}"),
    };

    let mut out = String::with_capacity(prefix.len() + text.len() + suffix.len());
    out.push_str(prefix);
    out.push_str(text);
    out.push_str(suffix);
    Cow::Owned(out)
}

fn is_bidi_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{061C}'
    )
}

fn apply_text_transform(text: &str, transform: TextTransform) -> Cow<'_, str> {
    match transform {
        TextTransform::None => Cow::Borrowed(text),
        TextTransform::Uppercase => Cow::Owned(text.to_uppercase()),
        TextTransform::Lowercase => Cow::Owned(text.to_lowercase()),
        TextTransform::Capitalize => {
            let mut out = String::with_capacity(text.len());
            let mut at_word_start = true;
            for ch in text.chars() {
                if ch.is_alphabetic() {
                    if at_word_start {
                        for uc in ch.to_uppercase() {
                            out.push(uc);
                        }
                        at_word_start = false;
                    } else {
                        out.push(ch);
                    }
                } else {
                    out.push(ch);
                    if ch.is_whitespace() || ch == '-' || ch == '/' {
                        at_word_start = true;
                    }
                }
            }
            Cow::Owned(out)
        }
    }
}

/// Shapes a sequence of [`InlineItem`]s into wrapped, aligned [`ShapedLine`]s within `max_width`.
pub(crate) fn shape_inline_items(
    items: &[InlineItem],
    block_style: &ComputedStyle,
    max_width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> Vec<ShapedLine> {
    shape_inline_items_with_indent(items, block_style, true, max_width, font_cx, layout_cx)
}

/// Shapes a sequence of [`InlineItem`]s into wrapped, aligned [`ShapedLine`]s within `max_width`,
/// optionally applying `block_style.text_indent`.
pub(crate) fn shape_inline_items_with_indent(
    items: &[InlineItem],
    block_style: &ComputedStyle,
    apply_text_indent: bool,
    max_width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> Vec<ShapedLine> {
    let mut prepared = PreparedInline::prepare_with_indent(
        items,
        block_style,
        apply_text_indent,
        font_cx,
        layout_cx,
    );
    prepared.break_lines(max_width)
}

/// Shapes a sequence of [`InlineItem`]s into wrapped, aligned [`ShapedLineEntry`]s
/// (preserving per-line footnote calls) within `max_width`.
pub(crate) fn shape_inline_entries_with_indent(
    items: &[InlineItem],
    block_style: &ComputedStyle,
    apply_text_indent: bool,
    max_width: Pt,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> Vec<ShapedLineEntry> {
    let mut prepared = PreparedInline::prepare_with_indent(
        items,
        block_style,
        apply_text_indent,
        font_cx,
        layout_cx,
    );
    prepared.break_lines_with_footnotes(max_width)
}

/// Shapes a sequence of [`InlineItem`]s into wrapped, aligned [`ShapedLineEntry`]s,
/// optionally applying CSS `::first-letter` and `::first-line` pseudo-element styles.
///
/// Falls through directly to [`shape_inline_entries_with_indent`] when both pseudo styles
/// are `None`, incurring zero overhead on normal blocks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn shape_inline_entries_with_pseudos(
    items: &[InlineItem],
    block_style: &ComputedStyle,
    apply_text_indent: bool,
    max_width: Pt,
    first_letter_style: Option<&ComputedStyle>,
    first_line_style: Option<&ComputedStyle>,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> Vec<ShapedLineEntry> {
    if first_letter_style.is_none() && first_line_style.is_none() {
        return shape_inline_entries_with_indent(
            items,
            block_style,
            apply_text_indent,
            max_width,
            font_cx,
            layout_cx,
        );
    }

    let (base_items, fl_range_bytes) = if let Some(fl_style) = first_letter_style {
        apply_first_letter_to_items(items, fl_style)
    } else {
        (items.to_vec(), None)
    };

    let Some(fline_style) = first_line_style else {
        return shape_inline_entries_with_indent(
            &base_items,
            block_style,
            apply_text_indent,
            max_width,
            font_cx,
            layout_cx,
        );
    };

    // Pass 1: find the character/byte boundary where the first wrapped line ends using
    // `::first-line` metrics so font-size / family / spacing changes affect line wrapping.
    let probe_items = apply_first_line_to_items(
        &base_items,
        fline_style,
        usize::MAX,
        fl_range_bytes.as_ref(),
    );
    let mut probe = PreparedInline::prepare_with_indent(
        &probe_items,
        block_style,
        apply_text_indent,
        font_cx,
        layout_cx,
    );
    let probe_lines = probe.break_lines_with_footnotes(max_width);
    let Some(first_line_end_chars) = probe_lines.first().map(count_line_chars) else {
        return probe_lines;
    };
    if first_line_end_chars == 0 {
        return probe_lines;
    }

    // Pass 2: apply `::first-line` style to line 0 (skipping `::first-letter` bytes so
    // `::first-letter` retains higher specificity per CSS Pseudo-Elements Level 4).
    let styled_items = apply_first_line_to_items(
        &base_items,
        fline_style,
        first_line_end_chars,
        fl_range_bytes.as_ref(),
    );
    shape_inline_entries_with_indent(
        &styled_items,
        block_style,
        apply_text_indent,
        max_width,
        font_cx,
        layout_cx,
    )
}

/// Translates `font-variant-numeric` and explicit `font-feature-settings` into Parley
/// `FontFeature` entries, with explicit `font-feature-settings` overriding matching tags.
fn build_font_features(style: &ComputedStyle) -> Vec<FontFeature> {
    let fvn = style.font_variant_numeric;
    let explicit = style.font_feature_settings();
    if fvn.is_normal() && explicit.is_empty() {
        return Vec::new();
    }
    let mut features = Vec::new();
    if !fvn.is_normal() {
        match fvn.spacing {
            Some(NumericSpacing::TabularNums) => {
                features.push(FontFeature::new(Tag::new(b"tnum"), 1));
            }
            Some(NumericSpacing::ProportionalNums) => {
                features.push(FontFeature::new(Tag::new(b"pnum"), 1));
            }
            None => {}
        }
        match fvn.figure {
            Some(NumericFigure::LiningNums) => {
                features.push(FontFeature::new(Tag::new(b"lnum"), 1));
            }
            Some(NumericFigure::OldstyleNums) => {
                features.push(FontFeature::new(Tag::new(b"onum"), 1));
            }
            None => {}
        }
        match fvn.fraction {
            Some(NumericFraction::DiagonalFractions) => {
                features.push(FontFeature::new(Tag::new(b"frac"), 1));
            }
            Some(NumericFraction::StackedFractions) => {
                features.push(FontFeature::new(Tag::new(b"afrc"), 1));
            }
            None => {}
        }
        if fvn.slashed_zero {
            features.push(FontFeature::new(Tag::new(b"zero"), 1));
        }
    }
    for setting in explicit {
        let tag = Tag::from_bytes(setting.tag);
        let value = u16::try_from(setting.value).unwrap_or(u16::MAX);
        if let Some(existing) = features.iter_mut().find(|f| f.tag == tag) {
            existing.value = value;
        } else {
            features.push(FontFeature::new(tag, value));
        }
    }
    features
}

fn build_font_variations(style: &ComputedStyle) -> Vec<FontVariation> {
    let variations = style.font_variation_settings();
    if variations.is_empty() {
        return Vec::new();
    }
    variations
        .iter()
        .map(|v| FontVariation::new(Tag::from_bytes(v.tag), v.value))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn make_text_style<'a, 'b>(
    style: &ComputedStyle,
    families: &'a [FontFamilyName<'a>],
    features: &'b [FontFeature],
    variations: &'b [FontVariation],
    preserve_whitespace: bool,
    link_id: u32,
    decorations_id: u32,
    text_shadows_id: u32,
    footnote_id: u32,
    inline_opacity: f32,
    struct_node: Option<StructNodeId>,
    link_struct_node: Option<StructNodeId>,
) -> TextStyle<'a, 'b, TextBrush> {
    let (ws_collapse, raw_wrap_mode) = if preserve_whitespace {
        (
            WhiteSpaceCollapse::Preserve,
            if style.white_space.wraps() {
                TextWrapMode::Wrap
            } else {
                TextWrapMode::NoWrap
            },
        )
    } else {
        match style.white_space {
            WhiteSpace::Normal => (WhiteSpaceCollapse::Collapse, TextWrapMode::Wrap),
            WhiteSpace::NoWrap => (WhiteSpaceCollapse::Collapse, TextWrapMode::NoWrap),
            WhiteSpace::Pre => (WhiteSpaceCollapse::Preserve, TextWrapMode::NoWrap),
            WhiteSpace::PreWrap => (WhiteSpaceCollapse::Preserve, TextWrapMode::Wrap),
            WhiteSpace::PreLine => (WhiteSpaceCollapse::PreserveBreaks, TextWrapMode::Wrap),
            WhiteSpace::BreakSpaces => (WhiteSpaceCollapse::BreakSpaces, TextWrapMode::Wrap),
        }
    };
    let wrap_mode = if style.text_wrap_mode == pagedom_css::TextWrapMode::NoWrap {
        TextWrapMode::NoWrap
    } else {
        raw_wrap_mode
    };

    let overflow_wrap = match style.overflow_wrap {
        CssOverflowWrap::Normal => ParleyOverflowWrap::Normal,
        CssOverflowWrap::BreakWord => ParleyOverflowWrap::BreakWord,
        CssOverflowWrap::Anywhere => ParleyOverflowWrap::Anywhere,
    };

    let word_break = match style.word_break {
        CssWordBreak::Normal => ParleyWordBreak::Normal,
        CssWordBreak::BreakAll => ParleyWordBreak::BreakAll,
        CssWordBreak::KeepAll => ParleyWordBreak::KeepAll,
    };

    let locale = style.lang().and_then(|l| Language::parse(l).ok());

    let color = apply_alpha_scale(style.color, inline_opacity);

    let font_features = if features.is_empty() {
        FontFeatures::empty()
    } else {
        FontFeatures::List(Cow::Borrowed(features))
    };

    let font_variations = if variations.is_empty() {
        FontVariations::empty()
    } else {
        FontVariations::List(Cow::Borrowed(variations))
    };

    TextStyle {
        font_family: FontFamily::List(Cow::Borrowed(families)),
        font_size: style.font_size.raw().max(0.1),
        font_weight: FontWeight::new(f32::from(style.font_weight)),
        font_style: match style.font_style {
            CssFontStyle::Normal => ParleyFontStyle::Normal,
            CssFontStyle::Italic => ParleyFontStyle::Italic,
            CssFontStyle::Oblique => ParleyFontStyle::Oblique(None),
        },
        font_features,
        font_variations,
        line_height: match style.line_height {
            pagedom_css::LineHeight::Number(n) => LineHeight::FontSizeRelative(n.max(0.5)),
            pagedom_css::LineHeight::Length(pt) => LineHeight::Absolute(pt.raw().max(0.0)),
        },
        letter_spacing: style.letter_spacing.raw(),
        word_spacing: style.word_spacing.raw(),
        locale,
        brush: TextBrush {
            color,
            cmyk_color: cmyk_to_bits(apply_cmyk_alpha_scale(style.cmyk_color(), inline_opacity)),
            link_id,
            decorations_id,
            text_shadows_id,
            visible: style.visibility == Visibility::Visible,
            vertical_align: match style.vertical_align {
                VerticalAlign::Super | VerticalAlign::Sub => style.vertical_align,
                _ => VerticalAlign::Baseline,
            },
            footnote_id,
            struct_node,
            link_struct_node,
        },
        white_space_collapse: ws_collapse,
        text_wrap_mode: wrap_mode,
        overflow_wrap,
        word_break,
        ..TextStyle::default()
    }
}

fn to_parley_families(families: &[String]) -> Vec<FontFamilyName<'_>> {
    let mut out = Vec::with_capacity(families.len() + 1);
    for family in families {
        let trimmed = family.trim();
        if trimmed.is_empty() {
            continue;
        }
        let name = if trimmed.eq_ignore_ascii_case("sans-serif") {
            FontFamilyName::Generic(GenericFamily::SansSerif)
        } else if trimmed.eq_ignore_ascii_case("serif") {
            FontFamilyName::Generic(GenericFamily::Serif)
        } else if trimmed.eq_ignore_ascii_case("monospace") {
            FontFamilyName::Generic(GenericFamily::Monospace)
        } else if trimmed.eq_ignore_ascii_case("cursive") {
            FontFamilyName::Generic(GenericFamily::Cursive)
        } else if trimmed.eq_ignore_ascii_case("fantasy") {
            FontFamilyName::Generic(GenericFamily::Fantasy)
        } else if trimmed.eq_ignore_ascii_case("system-ui")
            || trimmed.eq_ignore_ascii_case("-apple-system")
            || trimmed.eq_ignore_ascii_case("blinkmacsystemfont")
        {
            FontFamilyName::Generic(GenericFamily::SystemUi)
        } else if trimmed.eq_ignore_ascii_case("ui-sans-serif") {
            FontFamilyName::Generic(GenericFamily::UiSansSerif)
        } else if trimmed.eq_ignore_ascii_case("ui-serif") {
            FontFamilyName::Generic(GenericFamily::UiSerif)
        } else if trimmed.eq_ignore_ascii_case("ui-monospace") {
            FontFamilyName::Generic(GenericFamily::UiMonospace)
        } else {
            FontFamilyName::Named(Cow::Borrowed(trimmed))
        };
        out.push(name);
    }
    if out.is_empty() {
        out.push(FontFamilyName::Generic(GenericFamily::SansSerif));
    }
    out
}

/// Merged visual atom within a shaped run (combines ligature continuation clusters).
struct AtomEntry {
    style_index: u16,
    color: Color,
    cmyk_color: Option<[u32; 5]>,
    link_id: u32,
    decorations_id: u32,
    text_shadows_id: u32,
    visible: bool,
    vertical_align: VerticalAlign,
    struct_node: Option<StructNodeId>,
    link_struct_node: Option<StructNodeId>,
    text_range: Range<usize>,
    glyphs: Vec<parley::Glyph>,
    advance: f32,
}

/// Converts a laid-out `parley::Layout` into independent [`ShapedLineEntry`]s carrying
/// zero-copy font references, cluster-accurate UTF-8 text ranges, and per-line footnote calls.
fn extract_shaped_lines_with_footnotes(
    layout: &Layout<TextBrush>,
    text: &str,
    link_table: &[String],
    decorations_table: &[ActiveDecorations],
    text_shadows_table: &[Vec<TextShadow>],
    footnotes_table: &[FootnoteItem],
) -> Vec<ShapedLineEntry> {
    let mut shaped_lines = Vec::with_capacity(layout.len());

    for line in layout.lines() {
        let metrics = line.metrics();
        let line_top = metrics.block_min_coord;
        let line_height = Pt(metrics.line_height.max(0.0));
        let baseline = Pt((metrics.baseline - line_top).max(0.0));

        let mut runs_out = Vec::new();
        let mut cursor_x = metrics.inline_min_coord + metrics.offset;
        let mut seen_fn_ids: Vec<u32> = Vec::new();

        for run in line.runs() {
            if !footnotes_table.is_empty() {
                for cluster in run.visual_clusters() {
                    let fid = cluster.style().brush.footnote_id;
                    if fid > 0 && !seen_fn_ids.contains(&fid) {
                        seen_fn_ids.push(fid);
                    }
                }
            }
            extract_run_groups(
                &run,
                text,
                link_table,
                decorations_table,
                text_shadows_table,
                baseline,
                &mut cursor_x,
                &mut runs_out,
            );
        }

        let footnotes = seen_fn_ids
            .into_iter()
            .filter_map(|fid| footnotes_table.get((fid - 1) as usize).cloned())
            .collect();

        shaped_lines.push(ShapedLineEntry {
            line: ShapedLine {
                height: line_height,
                baseline,
                runs: runs_out,
            },
            footnotes,
        });
    }

    shaped_lines
}

fn resolve_thickness(t: TextDecorationThickness, font_metric: f32, font_size: f32) -> f32 {
    let default_t = if font_metric > 0.05 {
        font_metric
    } else {
        (font_size / 16.0).max(0.5)
    };
    match t {
        TextDecorationThickness::Auto | TextDecorationThickness::FromFont => default_t,
        TextDecorationThickness::Length(pt) => pt.raw().max(0.25),
        TextDecorationThickness::Percent(pct) => ((pct / 100.0) * font_size).max(0.25),
    }
}

fn build_run_decorations(
    active: ActiveDecorations,
    font_size: f32,
    ascent: f32,
    underline_offset: f32,
    underline_size: f32,
    strikethrough_offset: f32,
    strikethrough_size: f32,
) -> RunDecorations {
    if active.is_empty() {
        return RunDecorations::default();
    }
    let underline = active.underline.map(|spec| {
        let thickness = resolve_thickness(spec.thickness, underline_size, font_size);
        // `underline_offset` from parley is Y-up (negative below baseline); convert to Y-down.
        let top_below = if underline_offset == 0.0 {
            font_size * 0.12
        } else {
            -underline_offset
        };
        let extra_offset = match active.underline_offset {
            TextUnderlineOffset::Auto => 0.0,
            TextUnderlineOffset::Length(pt) => pt.raw(),
            TextUnderlineOffset::Percent(pct) => (pct / 100.0) * font_size,
        };
        RunDecorationLine {
            style: spec.style,
            color: spec.color,
            thickness: Pt(thickness),
            y_offset: Pt(top_below + extra_offset + thickness * 0.5),
        }
    });
    let overline = active.overline.map(|spec| {
        let thickness = resolve_thickness(spec.thickness, underline_size, font_size);
        let asc = if ascent > 0.0 {
            ascent
        } else {
            font_size * 0.8
        };
        RunDecorationLine {
            style: spec.style,
            color: spec.color,
            thickness: Pt(thickness),
            y_offset: Pt(-asc + thickness * 0.5),
        }
    });
    let line_through = active.line_through.map(|spec| {
        let thickness = resolve_thickness(spec.thickness, strikethrough_size, font_size);
        let above = if strikethrough_offset > 0.0 {
            strikethrough_offset
        } else {
            ascent * 0.45
        };
        RunDecorationLine {
            style: spec.style,
            color: spec.color,
            thickness: Pt(thickness),
            y_offset: Pt(-above + thickness * 0.5),
        }
    });
    RunDecorations {
        underline,
        overline,
        line_through,
    }
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn extract_run_groups(
    run: &parley::Run<'_, TextBrush>,
    text: &str,
    link_table: &[String],
    decorations_table: &[ActiveDecorations],
    text_shadows_table: &[Vec<TextShadow>],
    baseline: Pt,
    cursor_x: &mut f32,
    runs_out: &mut Vec<ShapedGlyphRun>,
) {
    let visual_clusters: Vec<_> = run.visual_clusters().collect();
    if visual_clusters.is_empty() {
        return;
    }

    let font_data = run.font();
    let (arc_bytes, blob_id) = font_data.data.clone().into_raw_parts();
    let variations: Vec<([u8; 4], f32)> = run
        .synthesis()
        .variation_settings()
        .map(|(tag, val)| (tag.to_bytes(), val))
        .collect();
    let font_ref = FontRef {
        id: blob_id,
        data: Arc::clone(&arc_bytes),
        index: font_data.index,
        variations,
    };
    let font_size_f32 = run.font_size();
    let font_size = Pt(font_size_f32);
    let fm = run.font_metrics();
    let atom_entries = merge_visual_atoms(&visual_clusters, run.is_rtl());

    let mut group_start = 0;
    while group_start < atom_entries.len() {
        let group_style = atom_entries[group_start].style_index;
        let group_color = atom_entries[group_start].color;
        let group_cmyk = atom_entries[group_start].cmyk_color;
        let group_link_id = atom_entries[group_start].link_id;
        let group_dec_id = atom_entries[group_start].decorations_id;
        let group_shadows_id = atom_entries[group_start].text_shadows_id;
        let group_visible = atom_entries[group_start].visible;
        let group_valign = atom_entries[group_start].vertical_align;
        let group_struct_node = atom_entries[group_start].struct_node;
        let group_link_struct_node = atom_entries[group_start].link_struct_node;
        let mut group_end = group_start + 1;
        while group_end < atom_entries.len()
            && atom_entries[group_end].style_index == group_style
            && atom_entries[group_end].cmyk_color == group_cmyk
            && atom_entries[group_end].link_id == group_link_id
            && atom_entries[group_end].decorations_id == group_dec_id
            && atom_entries[group_end].text_shadows_id == group_shadows_id
            && atom_entries[group_end].visible == group_visible
            && atom_entries[group_end].vertical_align == group_valign
            && atom_entries[group_end].struct_node == group_struct_node
            && atom_entries[group_end].link_struct_node == group_link_struct_node
        {
            group_end += 1;
        }

        let group = &atom_entries[group_start..group_end];
        let run_x = *cursor_x;
        let mut group_advance = 0.0_f32;
        let mut min_byte = usize::MAX;
        let mut max_byte = 0_usize;
        let mut has_glyphs = false;

        for entry in group {
            group_advance += entry.advance;
            if !entry.glyphs.is_empty() {
                has_glyphs = true;
                min_byte = min_byte.min(entry.text_range.start);
                max_byte = max_byte.max(entry.text_range.end);
            }
        }

        if has_glyphs && min_byte <= max_byte && max_byte <= text.len() {
            let slice_start = floor_char_boundary(text, min_byte);
            let slice_end = ceil_char_boundary(text, max_byte);
            let run_text = text[slice_start..slice_end].to_owned();
            let run_text_len = run_text.len();

            let mut shaped_glyphs = Vec::new();
            for entry in group {
                if entry.glyphs.is_empty() {
                    continue;
                }
                let local_start = floor_char_boundary(
                    &run_text,
                    entry
                        .text_range
                        .start
                        .saturating_sub(slice_start)
                        .min(run_text_len),
                );
                let local_end = ceil_char_boundary(
                    &run_text,
                    entry
                        .text_range
                        .end
                        .saturating_sub(slice_start)
                        .clamp(local_start, run_text_len),
                );
                let local_range = local_start..local_end;
                let cluster_text = run_text.get(local_start..local_end).unwrap_or("");
                let only_bidi_controls =
                    !cluster_text.is_empty() && cluster_text.chars().all(is_bidi_format_char);

                for g in &entry.glyphs {
                    if g.id == 0 && only_bidi_controls {
                        continue;
                    }
                    shaped_glyphs.push(ShapedGlyph {
                        glyph_id: g.id,
                        x_advance: g.advance,
                        x_offset: g.x,
                        y_offset: g.y,
                        text_range: local_range.clone(),
                    });
                }
            }

            if !shaped_glyphs.is_empty() {
                let link_href = if group_link_id > 0 {
                    link_table.get((group_link_id - 1) as usize).cloned()
                } else {
                    None
                };
                let active_dec = if group_dec_id > 0 {
                    decorations_table
                        .get((group_dec_id - 1) as usize)
                        .copied()
                        .unwrap_or_default()
                } else {
                    ActiveDecorations::default()
                };
                let text_shadows = if group_shadows_id > 0 {
                    text_shadows_table
                        .get((group_shadows_id - 1) as usize)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let decorations = build_run_decorations(
                    active_dec,
                    font_size_f32,
                    fm.ascent,
                    fm.underline_offset,
                    fm.underline_size,
                    fm.strikethrough_offset,
                    fm.strikethrough_size,
                );
                let effective_baseline = match group_valign {
                    VerticalAlign::Super => Pt(baseline.raw() - 0.40 * font_size_f32),
                    VerticalAlign::Sub => Pt(baseline.raw() + 0.25 * font_size_f32),
                    _ => baseline,
                };
                runs_out.push(ShapedGlyphRun {
                    font: font_ref.clone(),
                    font_size,
                    color: group_color,
                    x_offset: Pt(run_x),
                    baseline_offset: effective_baseline,
                    advance: Pt(group_advance),
                    text: run_text,
                    glyphs: shaped_glyphs,
                    decorations,
                    visible: group_visible,
                    cmyk_color: bits_to_cmyk(group_cmyk),
                    text_shadows,
                    link_href,
                    struct_node: group_struct_node,
                    link_struct_node: group_link_struct_node,
                });
            }
        }

        *cursor_x += group_advance;
        group_start = group_end;
    }
}

fn merge_visual_atoms(
    visual_clusters: &[parley::Cluster<'_, TextBrush>],
    is_rtl: bool,
) -> Vec<AtomEntry> {
    let mut atom_entries = Vec::with_capacity(visual_clusters.len());
    let mut idx = 0;

    while idx < visual_clusters.len() {
        let cluster = visual_clusters[idx];
        let style_index = cluster.style_index();
        let brush = cluster.style().brush;
        let color = brush.color;
        let cmyk_color = brush.cmyk_color;
        let link_id = brush.link_id;
        let decorations_id = brush.decorations_id;
        let text_shadows_id = brush.text_shadows_id;
        let visible = brush.visible;
        let vertical_align = brush.vertical_align;
        let struct_node = brush.struct_node;
        let link_struct_node = brush.link_struct_node;
        let mut byte_start = cluster.text_range().start;
        let mut byte_end = cluster.text_range().end;
        let mut glyphs: Vec<parley::Glyph> = cluster.glyphs().collect();
        let mut advance = cluster.advance();

        if !is_rtl && cluster.is_ligature_start() {
            while idx + 1 < visual_clusters.len()
                && visual_clusters[idx + 1].is_ligature_continuation()
            {
                idx += 1;
                let cont = visual_clusters[idx];
                let r = cont.text_range();
                byte_start = byte_start.min(r.start);
                byte_end = byte_end.max(r.end);
                advance += cont.advance();
            }
        } else if is_rtl && cluster.is_ligature_continuation() {
            while idx + 1 < visual_clusters.len() {
                idx += 1;
                let next_c = visual_clusters[idx];
                let r = next_c.text_range();
                byte_start = byte_start.min(r.start);
                byte_end = byte_end.max(r.end);
                advance += next_c.advance();
                if next_c.is_ligature_start() {
                    glyphs.extend(next_c.glyphs());
                    break;
                }
            }
        }

        let glyph_adv: f32 = glyphs.iter().map(|g| g.advance).sum();
        let effective_advance = if glyphs.is_empty() {
            advance
        } else {
            glyph_adv
        };

        atom_entries.push(AtomEntry {
            style_index,
            color,
            cmyk_color,
            link_id,
            decorations_id,
            text_shadows_id,
            visible,
            vertical_align,
            struct_node,
            link_struct_node,
            text_range: byte_start..byte_end,
            glyphs,
            advance: effective_advance,
        });
        idx += 1;
    }

    atom_entries
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

// ---------------------------------------------------------------------------
// Special glyph resolution (`-`, `…` / `...`) with per-document probe caching
// ---------------------------------------------------------------------------

#[derive(Hash, PartialEq, Eq)]
struct GlyphProbeKey {
    font_family: Arc<[String]>,
    font_size_bits: u32,
    font_weight: u16,
    font_style: u8,
    letter_spacing_bits: u32,
    word_spacing_bits: u32,
    lang: Option<Arc<str>>,
    features: Vec<([u8; 4], u16)>,
    variations: Vec<([u8; 4], u32)>,
    sample: String,
}

impl GlyphProbeKey {
    fn from_style(style: &ComputedStyle, sample: &str) -> Self {
        let features = build_font_features(style)
            .into_iter()
            .map(|f| (f.tag.to_bytes(), f.value))
            .collect();
        let variations = style
            .font_variation_settings()
            .iter()
            .map(|v| (v.tag, normalize_f32_bits(v.value)))
            .collect();
        Self {
            font_family: Arc::clone(&style.font_family),
            font_size_bits: normalize_f32_bits(style.font_size.raw().max(0.1)),
            font_weight: style.font_weight,
            font_style: match style.font_style {
                CssFontStyle::Normal => 0,
                CssFontStyle::Italic => 1,
                CssFontStyle::Oblique => 2,
            },
            letter_spacing_bits: normalize_f32_bits(style.letter_spacing.raw()),
            word_spacing_bits: normalize_f32_bits(style.word_spacing.raw()),
            lang: style.lang_arc(),
            features,
            variations,
            sample: sample.to_owned(),
        }
    }
}

#[inline]
fn normalize_f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0_f32.to_bits()
    } else {
        v.to_bits()
    }
}

#[derive(Default)]
struct GlyphProbeCache {
    coverage: HashMap<GlyphProbeKey, bool>,
    special: HashMap<GlyphProbeKey, Option<SpecialGlyph>>,
}

thread_local! {
    static GLYPH_PROBE_CACHE: std::cell::RefCell<Option<GlyphProbeCache>> =
        const { std::cell::RefCell::new(None) };
}

/// RAII guard enabling thread-local caching of `font_covers_text` / `resolve_special_glyph`
/// probes for the duration of a single document layout (or worker chunk).
pub(crate) struct GlyphProbeCacheGuard {
    owned: bool,
}

impl GlyphProbeCacheGuard {
    pub(crate) fn start() -> Self {
        let owned = GLYPH_PROBE_CACHE.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(GlyphProbeCache::default());
                true
            } else {
                false
            }
        });
        Self { owned }
    }
}

impl Drop for GlyphProbeCacheGuard {
    fn drop(&mut self) {
        if self.owned {
            GLYPH_PROBE_CACHE.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
}

/// Returns `true` when `sample` shapes under `style` with at least one glyph and
/// zero `.notdef` (`glyph_id == 0`) glyphs across all runs.
pub(crate) fn font_covers_text(
    style: &ComputedStyle,
    sample: &str,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> bool {
    if sample.is_empty() {
        return true;
    }
    let cache_active = GLYPH_PROBE_CACHE.with(|cell| cell.borrow().is_some());
    let key = if cache_active {
        let k = GlyphProbeKey::from_style(style, sample);
        let hit = GLYPH_PROBE_CACHE.with(|cell| {
            cell.borrow()
                .as_ref()
                .and_then(|c| c.coverage.get(&k).copied())
        });
        if let Some(covered) = hit {
            return covered;
        }
        Some(k)
    } else {
        None
    };

    let families = to_parley_families(&style.font_family);
    let features = build_font_features(style);
    let variations = build_font_variations(style);
    let ts = make_text_style(
        style,
        &families,
        &features,
        &variations,
        true,
        0,
        0,
        0,
        0,
        1.0,
        None,
        None,
    );
    let mut builder = layout_cx.tree_builder(font_cx, 1.0, false, &ts);
    builder.push_text(sample);
    let (mut layout, text) = builder.build();
    layout.break_all_lines(None);
    let entries = extract_shaped_lines_with_footnotes(&layout, &text, &[], &[], &[], &[]);
    let covered = entries.first().is_some_and(|first| {
        !first.line.runs.is_empty()
            && first
                .line
                .runs
                .iter()
                .all(|r| !r.glyphs.is_empty() && r.glyphs.iter().all(|g| g.glyph_id != 0))
    });
    if let Some(k) = key {
        GLYPH_PROBE_CACHE.with(|cell| {
            if let Some(c) = cell.borrow_mut().as_mut() {
                c.coverage.insert(k, covered);
            }
        });
    }
    covered
}

fn resolve_special_glyph(
    style: &ComputedStyle,
    sample: &'static str,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> Option<SpecialGlyph> {
    let cache_active = GLYPH_PROBE_CACHE.with(|cell| cell.borrow().is_some());
    let key = if cache_active {
        let k = GlyphProbeKey::from_style(style, sample);
        let hit = GLYPH_PROBE_CACHE.with(|cell| {
            cell.borrow()
                .as_ref()
                .and_then(|c| c.special.get(&k).cloned())
        });
        if let Some(cached) = hit {
            return cached;
        }
        Some(k)
    } else {
        None
    };

    let families = to_parley_families(&style.font_family);
    let features = build_font_features(style);
    let variations = build_font_variations(style);
    let ts = make_text_style(
        style,
        &families,
        &features,
        &variations,
        true,
        0,
        0,
        0,
        0,
        1.0,
        None,
        None,
    );
    let mut builder = layout_cx.tree_builder(font_cx, 1.0, false, &ts);
    builder.push_text(sample);
    let (mut layout, text) = builder.build();
    layout.break_all_lines(None);
    let entries = extract_shaped_lines_with_footnotes(&layout, &text, &[], &[], &[], &[]);
    let resolved = entries
        .first()
        .and_then(|e| e.line.runs.first())
        .filter(|run| !run.glyphs.is_empty() && run.glyphs.iter().all(|g| g.glyph_id != 0))
        .map(|run| SpecialGlyph {
            text: sample,
            font: run.font.clone(),
            font_size: run.font_size,
            advance: run.advance.raw(),
            glyphs: run.glyphs.clone(),
        });
    if let Some(k) = key {
        GLYPH_PROBE_CACHE.with(|cell| {
            if let Some(c) = cell.borrow_mut().as_mut() {
                c.special.insert(k, resolved.clone());
            }
        });
    }
    resolved
}

fn resolve_ellipsis_glyph(
    style: &ComputedStyle,
    font_cx: &mut ParleyFontContext,
    layout_cx: &mut LayoutContext<TextBrush>,
) -> Option<SpecialGlyph> {
    resolve_special_glyph(style, "\u{2026}", font_cx, layout_cx)
        .or_else(|| resolve_special_glyph(style, "...", font_cx, layout_cx))
}

fn make_run_from_special(
    special: &SpecialGlyph,
    x_offset: f32,
    template: Option<&ShapedGlyphRun>,
    fallback_baseline: Pt,
) -> ShapedGlyphRun {
    let (
        color,
        cmyk_color,
        text_shadows,
        baseline_offset,
        decorations,
        visible,
        link_href,
        struct_node,
        link_struct_node,
    ) = if let Some(t) = template {
        (
            t.color,
            t.cmyk_color,
            t.text_shadows.clone(),
            t.baseline_offset,
            t.decorations,
            t.visible,
            t.link_href.clone(),
            t.struct_node,
            t.link_struct_node,
        )
    } else {
        (
            Color::BLACK,
            None,
            Vec::new(),
            fallback_baseline,
            RunDecorations::default(),
            true,
            None,
            None,
            None,
        )
    };
    ShapedGlyphRun {
        font: special.font.clone(),
        font_size: special.font_size,
        color,
        x_offset: Pt(x_offset),
        baseline_offset,
        advance: Pt(special.advance),
        text: special.text.to_owned(),
        glyphs: special.glyphs.clone(),
        decorations,
        visible,
        cmyk_color,
        text_shadows,
        link_href,
        struct_node,
        link_struct_node,
    }
}

// ---------------------------------------------------------------------------
// Hyphenation post-pass
// ---------------------------------------------------------------------------

fn reconstruct_with_soft_hyphens(
    word: &str,
    word_abs_start: usize,
    shy_positions: &[usize],
) -> String {
    let word_abs_end = word_abs_start + word.len();
    let relevant: Vec<usize> = shy_positions
        .iter()
        .copied()
        .filter(|&p| p > word_abs_start && p < word_abs_end)
        .collect();
    if relevant.is_empty() {
        return word.to_owned();
    }
    let mut out = String::with_capacity(word.len() + relevant.len() * SOFT_HYPHEN.len_utf8());
    let mut prev = 0usize;
    for abs_pos in relevant {
        let rel = abs_pos - word_abs_start;
        if rel <= word.len() && word.is_char_boundary(rel) && rel >= prev {
            out.push_str(&word[prev..rel]);
            out.push(SOFT_HYPHEN);
            prev = rel;
        }
    }
    out.push_str(&word[prev..]);
    out
}

/// Measures the exact horizontal advance of `&run.text[word_start..word_start + stripped_len]`
/// using the already-shaped glyphs inside `run`. Returns `f32::INFINITY` if the split falls
/// strictly inside a multi-character glyph cluster (e.g. a ligature) so we never corrupt shaping.
fn measure_word_prefix_advance(
    run: &ShapedGlyphRun,
    word_start: usize,
    stripped_len: usize,
) -> f32 {
    let split_byte = word_start + stripped_len;
    let mut adv = 0.0_f32;
    for g in &run.glyphs {
        if g.text_range.end <= word_start {
            continue;
        }
        if g.text_range.start < split_byte && g.text_range.end > split_byte {
            return f32::INFINITY;
        }
        if g.text_range.end <= split_byte {
            adv += g.x_advance;
        }
    }
    adv
}

fn split_run_at_byte(
    run: &ShapedGlyphRun,
    split_byte: usize,
) -> Option<(ShapedGlyphRun, ShapedGlyphRun)> {
    if split_byte == 0 || split_byte >= run.text.len() || !run.text.is_char_boundary(split_byte) {
        return None;
    }
    if run
        .glyphs
        .iter()
        .any(|g| g.text_range.start < split_byte && g.text_range.end > split_byte)
    {
        return None;
    }

    let mut left_glyphs = Vec::new();
    let mut right_glyphs = Vec::new();
    let mut left_adv = 0.0_f32;
    let mut right_adv = 0.0_f32;
    for g in &run.glyphs {
        if g.text_range.end <= split_byte {
            left_adv += g.x_advance;
            left_glyphs.push(g.clone());
        } else {
            right_adv += g.x_advance;
            right_glyphs.push(ShapedGlyph {
                glyph_id: g.glyph_id,
                x_advance: g.x_advance,
                x_offset: g.x_offset,
                y_offset: g.y_offset,
                text_range: (g.text_range.start - split_byte)..(g.text_range.end - split_byte),
            });
        }
    }
    if left_glyphs.is_empty() || right_glyphs.is_empty() {
        return None;
    }

    let left = ShapedGlyphRun {
        font: run.font.clone(),
        font_size: run.font_size,
        color: run.color,
        x_offset: run.x_offset,
        baseline_offset: run.baseline_offset,
        advance: Pt(left_adv),
        text: run.text[..split_byte].to_owned(),
        glyphs: left_glyphs,
        decorations: run.decorations,
        visible: run.visible,
        cmyk_color: run.cmyk_color,
        text_shadows: run.text_shadows.clone(),
        link_href: run.link_href.clone(),
        struct_node: run.struct_node,
        link_struct_node: run.link_struct_node,
    };
    let right = ShapedGlyphRun {
        font: run.font.clone(),
        font_size: run.font_size,
        color: run.color,
        x_offset: Pt(0.0),
        baseline_offset: run.baseline_offset,
        advance: Pt(right_adv),
        text: run.text[split_byte..].to_owned(),
        glyphs: right_glyphs,
        decorations: run.decorations,
        visible: run.visible,
        cmyk_color: run.cmyk_color,
        text_shadows: run.text_shadows.clone(),
        link_href: run.link_href.clone(),
        struct_node: run.struct_node,
        link_struct_node: run.link_struct_node,
    };
    Some((left, right))
}

fn line_right_edge(line: &ShapedLine) -> f32 {
    line.runs
        .iter()
        .map(|r| r.x_offset.raw() + r.advance.raw())
        .fold(0.0_f32, f32::max)
}

fn line_content_width(line: &ShapedLine) -> f32 {
    line.runs.iter().map(|r| r.advance.raw()).sum()
}

/// Remaps soft-hyphen byte offsets recorded in pre-collapse `raw` text into
/// exact byte offsets inside `parley`'s post-collapse `collapsed` text.
fn remap_soft_hyphen_offsets(raw: &str, collapsed: &str, raw_positions: &[usize]) -> Vec<usize> {
    if raw_positions.is_empty() {
        return Vec::new();
    }
    if raw == collapsed {
        return raw_positions.to_vec();
    }

    let mut out = Vec::with_capacity(raw_positions.len());
    let mut raw_iter = raw.char_indices().peekable();
    let mut col_iter = collapsed.char_indices().peekable();
    let mut pos_idx = 0usize;
    let mut last_col_pos = 0usize;

    while let Some(&(r_idx, r_ch)) = raw_iter.peek() {
        while pos_idx < raw_positions.len() && raw_positions[pos_idx] <= r_idx {
            if raw_positions[pos_idx] == r_idx {
                let col_pos = col_iter.peek().map_or(collapsed.len(), |&(c_idx, _)| c_idx);
                out.push(col_pos);
            }
            pos_idx += 1;
        }
        if pos_idx >= raw_positions.len() {
            break;
        }

        if let Some(&(c_idx, c_ch)) = col_iter.peek() {
            if r_ch == c_ch || (c_ch == ' ' && r_ch.is_whitespace()) {
                last_col_pos = c_idx + c_ch.len_utf8();
                raw_iter.next();
                col_iter.next();
            } else {
                // Leading, repeated, or trailing whitespace skipped by `WhiteSpaceCollapse`.
                raw_iter.next();
            }
        } else {
            break;
        }
    }

    while pos_idx < raw_positions.len() {
        if raw_positions[pos_idx] == raw.len() {
            out.push(last_col_pos.min(collapsed.len()));
        }
        pos_idx += 1;
    }

    out.dedup();
    out
}

/// Measures a `split_at_best_hyphen` candidate against `run`'s shaped glyphs.
///
/// `split_at_best_hyphen` appends a synthetic trailing `'-'` whenever the break
/// prefix did not already end with a hard hyphen (`'-'` or `'\u{2010}'`), so we
/// check whether `raw_word` starts with the stripped candidate before treating a
/// trailing `'-'` as an existing hard hyphen.
fn measure_hyphen_candidate(
    run: &ShapedGlyphRun,
    raw_word: &str,
    word_start: usize,
    candidate: &str,
    hyphen_advance: f32,
) -> f32 {
    let stripped = strip_soft_hyphens(candidate);
    let (prefix_len, added_hyphen) = if raw_word.starts_with(stripped.as_ref()) {
        (stripped.len(), false)
    } else if let Some(base) = stripped.strip_suffix('-') {
        (base.len(), true)
    } else {
        (stripped.len(), false)
    };
    let adv = measure_word_prefix_advance(run, word_start, prefix_len);
    if added_hyphen {
        adv + hyphen_advance
    } else {
        adv
    }
}

fn resolve_physical_align(align: TextAlign, direction: Direction) -> TextAlign {
    match (align, direction) {
        (TextAlign::Start, Direction::Rtl) | (TextAlign::End, Direction::Ltr) => TextAlign::Right,
        (TextAlign::Start, Direction::Ltr) | (TextAlign::End, Direction::Rtl) => TextAlign::Left,
        (other, _) => other,
    }
}

fn realign_line_runs(
    line: &mut ShapedLine,
    wrap_width: f32,
    align: TextAlign,
    direction: Direction,
    indent: f32,
) {
    let total_w = line_content_width(line);
    let slack = (wrap_width - total_w - indent).max(0.0);
    let mut x = match resolve_physical_align(align, direction) {
        TextAlign::Right => indent + slack,
        TextAlign::Center => indent + slack * 0.5,
        _ => indent,
    };
    for run in &mut line.runs {
        run.x_offset = Pt(x);
        x += run.advance.raw();
    }
}

fn realign_line_preserving_gaps(
    line: &mut ShapedLine,
    wrap_width: f32,
    align: TextAlign,
    direction: Direction,
    indent: f32,
) {
    let Some(first) = line.runs.first() else {
        return;
    };
    let min_x = first.x_offset.raw();
    let max_x = line_right_edge(line);
    let visual_w = (max_x - min_x).max(0.0);
    let slack = (wrap_width - visual_w - indent).max(0.0);
    let target_start = match resolve_physical_align(align, direction) {
        TextAlign::Right => indent + slack,
        TextAlign::Center => indent + slack * 0.5,
        _ => indent,
    };
    let delta = target_start - min_x;
    if delta.abs() > 1e-4 {
        for run in &mut line.runs {
            run.x_offset = Pt(run.x_offset.raw() + delta);
        }
    }
}

fn find_word_abs_start(full_text: &str, cursor: usize, needle: &str) -> Option<usize> {
    if needle.is_empty() || cursor > full_text.len() {
        return None;
    }
    let start = ceil_char_boundary(full_text, cursor);
    full_text
        .get(start..)
        .and_then(|tail| tail.find(needle))
        .map(|rel| start + rel)
}

fn trim_leading_whitespace_from_line(line: &mut ShapedLine) {
    while let Some(first) = line.runs.first_mut() {
        let ws_bytes = first
            .text
            .char_indices()
            .find(|(_, ch)| !ch.is_whitespace())
            .map_or(first.text.len(), |(idx, _)| idx);
        if ws_bytes == 0 {
            break;
        }
        if ws_bytes >= first.text.len() {
            line.runs.remove(0);
            continue;
        }
        if let Some((_, right)) = split_run_at_byte(first, ws_bytes) {
            *first = right;
        }
        break;
    }
}

fn is_already_hyphenated(prefix: &str) -> bool {
    prefix.ends_with('-') || prefix.ends_with('\u{2010}')
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn try_split_overflowing_line(
    entry: &ShapedLineEntry,
    wrap_width: f32,
    lang: Option<&str>,
    mode: HyphensMode,
    shy_positions: &[usize],
    full_text: &str,
    search_cursor: &mut usize,
    hyphen_glyph: &SpecialGlyph,
) -> Option<(ShapedLineEntry, ShapedLineEntry)> {
    let right_edge = line_right_edge(&entry.line);
    if right_edge <= wrap_width + 0.05 {
        return None;
    }

    let mut run_idx_hit = None;
    let mut split_byte_hit = 0usize;
    let mut append_hyphen = true;
    let mut local_cursor = *search_cursor;

    for (r_idx, run) in entry.line.runs.iter().enumerate() {
        let run_abs_start = find_word_abs_start(full_text, local_cursor, &run.text);
        if let Some(pos) = run_abs_start {
            local_cursor = pos;
        }
        if run.x_offset.raw() + run.advance.raw() <= wrap_width + 0.05 {
            if let Some(pos) = run_abs_start {
                local_cursor = pos + run.text.len();
            }
            continue;
        }

        let word_abs_base = run_abs_start.unwrap_or(local_cursor);
        let word_start = run
            .text
            .char_indices()
            .find(|(_, ch)| !ch.is_whitespace())
            .map_or(0, |(idx, _)| idx);
        let word_end = run
            .text
            .char_indices()
            .skip_while(|(idx, _)| *idx < word_start)
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(run.text.len(), |(idx, _)| idx);

        let raw_word = &run.text[word_start..word_end];
        if raw_word.is_empty() {
            continue;
        }
        let word_with_shy =
            reconstruct_with_soft_hyphens(raw_word, word_abs_base + word_start, shy_positions);
        let avail_w = (wrap_width - run.x_offset.raw()).max(0.0);

        let best = split_at_best_hyphen(&word_with_shy, avail_w, lang, mode, |candidate| {
            measure_hyphen_candidate(run, raw_word, word_start, candidate, hyphen_glyph.advance)
        });

        if let Some((prefix_with_shy, _)) = best {
            let stripped_prefix_len = strip_soft_hyphens(prefix_with_shy).len();
            let split_byte = word_start + stripped_prefix_len;
            if split_byte > word_start && split_byte < run.text.len() {
                run_idx_hit = Some(r_idx);
                split_byte_hit = split_byte;
                append_hyphen = !is_already_hyphenated(&run.text[..split_byte]);
                *search_cursor = word_abs_base + split_byte;
                break;
            }
        }
    }

    let r_idx = run_idx_hit?;
    let (left_run, right_run) = split_run_at_byte(&entry.line.runs[r_idx], split_byte_hit)?;

    let mut head_runs = entry.line.runs[..r_idx].to_vec();
    let hyphen_x = left_run.x_offset.raw() + left_run.advance.raw();
    let template = left_run.clone();
    head_runs.push(left_run);
    if append_hyphen {
        head_runs.push(make_run_from_special(
            hyphen_glyph,
            hyphen_x,
            Some(&template),
            entry.line.baseline,
        ));
    }

    let mut tail_runs = Vec::with_capacity(entry.line.runs.len() - r_idx);
    tail_runs.push(right_run);
    tail_runs.extend_from_slice(&entry.line.runs[r_idx + 1..]);

    let mut tail_line = ShapedLine {
        height: entry.line.height,
        baseline: entry.line.baseline,
        runs: tail_runs,
    };
    trim_leading_whitespace_from_line(&mut tail_line);

    let mut head_footnotes = Vec::new();
    let mut tail_footnotes = Vec::new();
    if !entry.footnotes.is_empty() {
        let mut head_search = 0usize;
        let mut tail_search = 0usize;
        for fn_item in &entry.footnotes {
            let call_text = eval_footnote_pseudo_text(
                fn_item.call_style.content(),
                fn_item.ordinal,
                &fn_item.counter_styles,
            );
            let call_size = fn_item.call_style.font_size.raw();
            let found_in_head = if call_text.is_empty() {
                false
            } else {
                head_runs[head_search..]
                    .iter()
                    .position(|r| {
                        r.text == call_text && (r.font_size.raw() - call_size).abs() < 0.25
                    })
                    .is_some_and(|rel| {
                        head_search += rel + 1;
                        true
                    })
            };
            if found_in_head {
                head_footnotes.push(fn_item.clone());
            } else if !call_text.is_empty()
                && let Some(rel) = tail_line.runs[tail_search..].iter().position(|r| {
                    r.text == call_text && (r.font_size.raw() - call_size).abs() < 0.25
                })
            {
                tail_search += rel + 1;
                tail_footnotes.push(fn_item.clone());
            } else if r_idx + 1 < entry.line.runs.len() {
                tail_footnotes.push(fn_item.clone());
            } else {
                head_footnotes.push(fn_item.clone());
            }
        }
    }

    let head = ShapedLineEntry {
        line: ShapedLine {
            height: entry.line.height,
            baseline: entry.line.baseline,
            runs: head_runs,
        },
        footnotes: head_footnotes,
    };
    let tail = ShapedLineEntry {
        line: tail_line,
        footnotes: tail_footnotes,
    };
    Some((head, tail))
}

#[allow(clippy::too_many_arguments)]
fn try_pull_up_hyphen(
    cur: &mut ShapedLineEntry,
    next: &mut ShapedLineEntry,
    wrap_width: f32,
    cur_indent: f32,
    lang: Option<&str>,
    mode: HyphensMode,
    align: TextAlign,
    direction: Direction,
    block_font_size: Pt,
    shy_positions: &[usize],
    full_text: &str,
    next_cursor: usize,
    hyphen_glyph: &SpecialGlyph,
) -> bool {
    // Skip pull-up on justified lines so Parley's inter-word spacing stays exact.
    if align == TextAlign::Justify {
        return false;
    }
    let Some(first_next_run) = next.line.runs.first() else {
        return false;
    };
    let cur_min_x = cur.line.runs.first().map_or(0.0, |r| r.x_offset.raw());
    let cur_visual_w = if cur.line.runs.is_empty() {
        0.0
    } else {
        (line_right_edge(&cur.line) - cur_min_x).max(0.0)
    };
    let cur_ends_with_ws = cur
        .line
        .runs
        .last()
        .is_some_and(|r| r.text.ends_with(char::is_whitespace));
    let space_w = if cur.line.runs.is_empty() || cur_ends_with_ws {
        0.0
    } else {
        block_font_size.raw() * 0.25
    };
    let slack = wrap_width - cur_indent - cur_visual_w - space_w;
    if slack <= hyphen_glyph.advance + 1.0 {
        return false;
    }

    let word_start = first_next_run
        .text
        .char_indices()
        .find(|(_, ch)| !ch.is_whitespace())
        .map_or(0, |(idx, _)| idx);
    let word_end = first_next_run
        .text
        .char_indices()
        .skip_while(|(idx, _)| *idx < word_start)
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(first_next_run.text.len(), |(idx, _)| idx);
    let raw_word = &first_next_run.text[word_start..word_end];
    if raw_word.is_empty() {
        return false;
    }

    let abs_base =
        find_word_abs_start(full_text, next_cursor, &first_next_run.text).unwrap_or(next_cursor);
    // Do not pull up across an explicit hard line break `\n`.
    if abs_base > 0 && full_text.as_bytes().get(abs_base - 1) == Some(&b'\n') {
        return false;
    }

    let word_with_shy =
        reconstruct_with_soft_hyphens(raw_word, abs_base + word_start, shy_positions);
    let best = split_at_best_hyphen(&word_with_shy, slack, lang, mode, |candidate| {
        measure_hyphen_candidate(
            first_next_run,
            raw_word,
            word_start,
            candidate,
            hyphen_glyph.advance,
        )
    });

    let Some((prefix_with_shy, _)) = best else {
        return false;
    };
    let stripped_len = strip_soft_hyphens(prefix_with_shy).len();
    let split_byte = word_start + stripped_len;
    let Some((mut left_run, right_run)) = split_run_at_byte(first_next_run, split_byte) else {
        return false;
    };

    let append_hyphen = !is_already_hyphenated(&left_run.text);
    let insert_x = if cur.line.runs.is_empty() {
        cur_indent
    } else {
        line_right_edge(&cur.line) + space_w
    };
    left_run.x_offset = Pt(insert_x);
    let template = left_run.clone();
    let hyphen_x = insert_x + left_run.advance.raw();
    cur.line.runs.push(left_run);
    if append_hyphen {
        cur.line.runs.push(make_run_from_special(
            hyphen_glyph,
            hyphen_x,
            Some(&template),
            cur.line.baseline,
        ));
    }
    realign_line_preserving_gaps(&mut cur.line, wrap_width, align, direction, cur_indent);

    next.line.runs[0] = right_run;
    realign_line_runs(&mut next.line, wrap_width, align, direction, 0.0);
    true
}

#[allow(clippy::too_many_arguments)]
fn apply_hyphenation_to_lines(
    entries: Vec<ShapedLineEntry>,
    forced_break_lines: &mut Vec<bool>,
    wrap_width: f32,
    first_line_indent: f32,
    lang: Option<&str>,
    mode: HyphensMode,
    align: TextAlign,
    direction: Direction,
    block_font_size: Pt,
    shy_positions: &[usize],
    full_text: &str,
    hyphen_glyph: &SpecialGlyph,
) -> Vec<ShapedLineEntry> {
    if entries.is_empty() {
        return entries;
    }

    // Step 1: Split any line that still overflows `wrap_width` (bounded iterations).
    let track_forced = !forced_break_lines.is_empty();
    let old_forced = if track_forced {
        std::mem::take(forced_break_lines)
    } else {
        Vec::new()
    };
    let mut out: Vec<ShapedLineEntry> = Vec::with_capacity(entries.len());
    let mut cursor = 0usize;
    for (entry_idx, entry) in entries.into_iter().enumerate() {
        let orig_forced = old_forced.get(entry_idx).copied().unwrap_or(false);
        let mut pending = entry;
        let mut splits = 0usize;
        while splits < 32 {
            let line_indent = if out.is_empty() {
                first_line_indent
            } else {
                0.0
            };
            if let Some((head, tail)) = try_split_overflowing_line(
                &pending,
                wrap_width,
                lang,
                mode,
                shy_positions,
                full_text,
                &mut cursor,
                hyphen_glyph,
            ) {
                let mut h = head;
                realign_line_runs(&mut h.line, wrap_width, align, direction, line_indent);
                out.push(h);
                if track_forced {
                    forced_break_lines.push(false);
                }
                pending = tail;
                realign_line_runs(&mut pending.line, wrap_width, align, direction, 0.0);
                splits += 1;
            } else {
                break;
            }
        }
        out.push(pending);
        if track_forced {
            forced_break_lines.push(orig_forced);
        }
    }

    // Step 2: Greedy pull-up of hyphenated prefix from line `i + 1` into remaining slack on line `i`.
    let mut line_cursor = 0usize;
    for i in 0..out.len().saturating_sub(1) {
        if let Some(first_run) = out[i].line.runs.first() {
            if let Some(pos) = find_word_abs_start(full_text, line_cursor, &first_run.text) {
                line_cursor = pos;
            }
        }
        let next_cursor = out[i].line.runs.iter().fold(line_cursor, |acc, r| {
            find_word_abs_start(full_text, acc, &r.text).map_or(acc, |p| p + r.text.len())
        });
        let cur_indent = if i == 0 { first_line_indent } else { 0.0 };
        let (left_slice, right_slice) = out.split_at_mut(i + 1);
        let _ = try_pull_up_hyphen(
            &mut left_slice[i],
            &mut right_slice[0],
            wrap_width,
            cur_indent,
            lang,
            mode,
            align,
            direction,
            block_font_size,
            shy_positions,
            full_text,
            next_cursor,
            hyphen_glyph,
        );
    }

    out
}

// ---------------------------------------------------------------------------
// `text-overflow: ellipsis` post-pass
// ---------------------------------------------------------------------------

fn apply_ellipsis_to_lines(
    entries: &mut [ShapedLineEntry],
    wrap_width: f32,
    ellipsis: &SpecialGlyph,
) {
    let budget = (wrap_width - ellipsis.advance).max(0.0);

    for entry in entries {
        if line_right_edge(&entry.line) <= wrap_width + 0.05 {
            continue;
        }
        let mut new_runs: Vec<ShapedGlyphRun> = Vec::new();
        let mut used_x = 0.0_f32;
        let mut last_template: Option<ShapedGlyphRun> = None;

        for run in &entry.line.runs {
            let run_start = run.x_offset.raw();
            if run_start >= budget {
                last_template = last_template.or_else(|| Some(run.clone()));
                break;
            }
            if run_start + run.advance.raw() <= budget {
                used_x = run_start + run.advance.raw();
                last_template = Some(run.clone());
                new_runs.push(run.clone());
                continue;
            }

            // Partially keep glyphs that fit within `budget`.
            let mut local_x = run_start;
            let mut kept_glyphs = Vec::new();
            let mut max_byte = 0usize;
            for g in &run.glyphs {
                if local_x + g.x_advance > budget {
                    break;
                }
                local_x += g.x_advance;
                max_byte = max_byte.max(g.text_range.end);
                kept_glyphs.push(g.clone());
            }
            if kept_glyphs.is_empty() {
                last_template = last_template.or_else(|| Some(run.clone()));
            } else {
                let text_end = floor_char_boundary(&run.text, max_byte);
                let mut truncated = run.clone();
                run.text[..text_end].clone_into(&mut truncated.text);
                truncated.glyphs = kept_glyphs;
                truncated.advance = Pt(local_x - run_start);
                used_x = local_x;
                last_template = Some(truncated.clone());
                new_runs.push(truncated);
            }
            break;
        }

        new_runs.push(make_run_from_special(
            ellipsis,
            used_x,
            last_template.as_ref(),
            entry.line.baseline,
        ));
        entry.line.runs = new_runs;
    }
}

/// Appends a trailing ellipsis (`…` / `...`) to the final kept line of a `line-clamp` block,
/// trimming trailing whitespace and (if needed) trailing glyphs so the ellipsis stays within
/// `wrap_width`.
fn append_ellipsis_to_clamped_line(
    entry: &mut ShapedLineEntry,
    wrap_width: f32,
    ellipsis: &SpecialGlyph,
) {
    // Trim trailing whitespace glyphs from the final run(s) so the ellipsis sits snugly after text.
    while let Some(last_run) = entry.line.runs.last_mut() {
        while let Some(last_g) = last_run.glyphs.last() {
            let slice = last_run
                .text
                .get(last_g.text_range.start..last_g.text_range.end)
                .unwrap_or("");
            if slice.is_empty() || slice.chars().all(char::is_whitespace) {
                let removed = last_run.glyphs.pop();
                if let Some(rg) = removed {
                    last_run.advance = Pt((last_run.advance.raw() - rg.x_advance).max(0.0));
                    let new_end = floor_char_boundary(&last_run.text, rg.text_range.start);
                    last_run.text.truncate(new_end);
                }
            } else {
                break;
            }
        }
        if last_run.glyphs.is_empty() {
            entry.line.runs.pop();
        } else {
            break;
        }
    }

    let budget = (wrap_width - ellipsis.advance).max(0.0);
    let mut new_runs: Vec<ShapedGlyphRun> = Vec::new();
    let mut used_x = 0.0_f32;
    let mut last_template: Option<ShapedGlyphRun> = None;

    for run in &entry.line.runs {
        let run_start = run.x_offset.raw();
        if run_start >= budget {
            last_template = last_template.or_else(|| Some(run.clone()));
            break;
        }
        if run_start + run.advance.raw() <= budget {
            used_x = run_start + run.advance.raw();
            last_template = Some(run.clone());
            new_runs.push(run.clone());
            continue;
        }
        let mut local_x = run_start;
        let mut kept_glyphs = Vec::new();
        let mut max_byte = 0usize;
        for g in &run.glyphs {
            if local_x + g.x_advance > budget {
                break;
            }
            local_x += g.x_advance;
            max_byte = max_byte.max(g.text_range.end);
            kept_glyphs.push(g.clone());
        }
        if kept_glyphs.is_empty() {
            last_template = last_template.or_else(|| Some(run.clone()));
        } else {
            let text_end = floor_char_boundary(&run.text, max_byte);
            let mut truncated = run.clone();
            run.text[..text_end].clone_into(&mut truncated.text);
            truncated.glyphs = kept_glyphs;
            truncated.advance = Pt(local_x - run_start);
            used_x = local_x;
            last_template = Some(truncated.clone());
            new_runs.push(truncated);
        }
        break;
    }

    new_runs.push(make_run_from_special(
        ellipsis,
        used_x,
        last_template.as_ref(),
        entry.line.baseline,
    ));
    entry.line.runs = new_runs;
}

// ---------------------------------------------------------------------------
// `::first-letter` and `::first-line` helpers
// ---------------------------------------------------------------------------

fn is_first_letter_punct(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '“' | '‘'
                | '”'
                | '’'
                | '«'
                | '»'
                | '‹'
                | '›'
                | '„'
                | '‚'
                | '「'
                | '」'
                | '『'
                | '』'
                | '（'
                | '）'
                | '［'
                | '］'
                | '｛'
                | '｝'
                | '—'
                | '–'
                | '¡'
                | '¿'
        )
}

fn is_combining_mark(ch: char) -> bool {
    matches!(ch, '\u{0300}'..='\u{036F}' | '\u{1AB0}'..='\u{1AFF}' | '\u{20D0}'..='\u{20FF}')
}

/// Returns `(leading_ws_end, first_letter_end)` byte indices in `text` per CSS
/// Pseudo-Elements Level 4 (leading punctuation + first alphanumeric + combining marks).
fn split_first_letter_range(text: &str) -> Option<(usize, usize)> {
    let mut chars = text.char_indices().peekable();
    let mut ws_end = 0usize;
    while let Some(&(idx, ch)) = chars.peek() {
        if ch.is_whitespace() {
            ws_end = idx + ch.len_utf8();
            chars.next();
        } else {
            break;
        }
    }

    let mut saw_letter = false;
    let mut end = ws_end;
    for (idx, ch) in chars {
        if !saw_letter {
            if is_first_letter_punct(ch) {
                end = idx + ch.len_utf8();
            } else if ch.is_alphanumeric() {
                saw_letter = true;
                end = idx + ch.len_utf8();
            } else {
                return None;
            }
        } else if is_combining_mark(ch) {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }

    if saw_letter {
        Some((ws_end, end))
    } else {
        None
    }
}

fn merge_pseudo_text_style(base: &ComputedStyle, pseudo: &ComputedStyle) -> Arc<ComputedStyle> {
    let mut merged = base.clone();
    merged.color = pseudo.color;
    let pseudo_cmyk = pseudo.cmyk_color();
    if pseudo_cmyk != merged.cmyk_color() {
        merged.inherited_rare_mut().cmyk_color = pseudo_cmyk;
    }
    merged.font_family = Arc::clone(&pseudo.font_family);
    merged.font_size = pseudo.font_size;
    merged.font_weight = pseudo.font_weight;
    merged.font_style = pseudo.font_style;
    merged.line_height = pseudo.line_height;
    merged.letter_spacing = pseudo.letter_spacing;
    merged.word_spacing = pseudo.word_spacing;
    merged.text_transform = pseudo.text_transform;
    merged.text_decoration = pseudo.text_decoration;
    let pseudo_feats = pseudo.font_feature_settings();
    if merged.font_feature_settings() != pseudo_feats {
        merged.inherited_rare_mut().font_feature_settings = pseudo_feats.to_vec();
    }
    merged.font_variant_numeric = pseudo.font_variant_numeric;
    merged.vertical_align = pseudo.vertical_align;
    merged.hyphens = pseudo.hyphens;
    Arc::new(merged)
}

fn apply_first_letter_to_items(
    items: &[InlineItem],
    first_letter_style: &ComputedStyle,
) -> (Vec<InlineItem>, Option<Range<usize>>) {
    let mut out = Vec::with_capacity(items.len() + 2);
    let mut applied = false;
    let mut fl_byte_range = None;
    let mut emitted_bytes = 0usize;

    for item in items {
        if applied {
            out.push(item.clone());
            continue;
        }
        if let InlineItem::Text {
            text,
            style,
            preserve_whitespace,
            decorations,
            inline_opacity,
            link_href,
            struct_node,
            link_struct_node,
        } = item
        {
            if let Some((ws_end, fl_end)) = split_first_letter_range(text) {
                applied = true;
                if ws_end > 0 {
                    out.push(InlineItem::Text {
                        text: text[..ws_end].to_owned(),
                        style: style.clone(),
                        preserve_whitespace: *preserve_whitespace,
                        decorations: *decorations,
                        inline_opacity: *inline_opacity,
                        link_href: link_href.clone(),
                        struct_node: *struct_node,
                        link_struct_node: *link_struct_node,
                    });
                    emitted_bytes += ws_end;
                }
                let fl_text = &text[ws_end..fl_end];
                let fl_merged = merge_pseudo_text_style(style, first_letter_style);
                let fl_dec = decorations.merge_with(
                    first_letter_style.text_decoration,
                    fl_merged.color,
                    *inline_opacity,
                );
                fl_byte_range = Some(emitted_bytes..(emitted_bytes + fl_text.len()));
                emitted_bytes += fl_text.len();
                out.push(InlineItem::Text {
                    text: fl_text.to_owned(),
                    style: fl_merged,
                    preserve_whitespace: *preserve_whitespace,
                    decorations: fl_dec,
                    inline_opacity: *inline_opacity,
                    link_href: link_href.clone(),
                    struct_node: *struct_node,
                    link_struct_node: *link_struct_node,
                });
                if fl_end < text.len() {
                    let rest = &text[fl_end..];
                    emitted_bytes += rest.len();
                    out.push(InlineItem::Text {
                        text: rest.to_owned(),
                        style: style.clone(),
                        preserve_whitespace: *preserve_whitespace,
                        decorations: *decorations,
                        inline_opacity: *inline_opacity,
                        link_href: link_href.clone(),
                        struct_node: *struct_node,
                        link_struct_node: *link_struct_node,
                    });
                }
                continue;
            }
            emitted_bytes += text.len();
        }
        out.push(item.clone());
    }

    (out, fl_byte_range)
}

fn count_line_chars(entry: &ShapedLineEntry) -> usize {
    entry.line.runs.iter().map(|r| r.text.chars().count()).sum()
}

fn count_collapsed_chars_and_split(
    text: &str,
    remaining: usize,
    preserve_ws: bool,
    prev_was_ws: &mut bool,
) -> (usize, Option<usize>) {
    let mut consumed = 0usize;
    for (idx, ch) in text.char_indices() {
        if consumed >= remaining {
            return (consumed, Some(idx));
        }
        if preserve_ws || !ch.is_whitespace() {
            consumed += 1;
            *prev_was_ws = false;
        } else if !*prev_was_ws {
            consumed += 1;
            *prev_was_ws = true;
        }
    }
    (consumed, None)
}

#[allow(clippy::too_many_lines)]
fn apply_first_line_to_items(
    items: &[InlineItem],
    first_line_style: &ComputedStyle,
    first_line_end_chars: usize,
    skip_first_letter_bytes: Option<&Range<usize>>,
) -> Vec<InlineItem> {
    let mut out = Vec::with_capacity(items.len() + 2);
    let mut seen_chars = 0usize;
    let mut seen_bytes = 0usize;
    // Leading collapsible whitespace is dropped by Parley, so start in the "after whitespace" state.
    let mut prev_was_ws = true;

    for item in items {
        if let InlineItem::Text {
            text,
            style,
            preserve_whitespace,
            decorations,
            inline_opacity,
            link_href,
            struct_node,
            link_struct_node,
        } = item
        {
            let item_byte_start = seen_bytes;
            let item_byte_end = seen_bytes + text.len();
            seen_bytes = item_byte_end;
            let preserve_ws = *preserve_whitespace || style.white_space.preserves_spaces();

            // Preserve `::first-letter` styling untouched when it precedes `::first-line`.
            if let Some(fl_range) = skip_first_letter_bytes {
                if item_byte_start >= fl_range.start && item_byte_end <= fl_range.end {
                    let (consumed, _) = count_collapsed_chars_and_split(
                        text,
                        usize::MAX,
                        preserve_ws,
                        &mut prev_was_ws,
                    );
                    seen_chars += consumed;
                    out.push(item.clone());
                    continue;
                }
            }

            if seen_chars >= first_line_end_chars {
                out.push(item.clone());
                continue;
            }

            let remaining = first_line_end_chars - seen_chars;
            let (consumed, split_opt) =
                count_collapsed_chars_and_split(text, remaining, preserve_ws, &mut prev_was_ws);
            let fl_merged = merge_pseudo_text_style(style, first_line_style);
            let fl_dec = decorations.merge_with(
                first_line_style.text_decoration,
                fl_merged.color,
                *inline_opacity,
            );

            if let Some(split_byte) = split_opt {
                seen_chars += consumed;
                if split_byte > 0 {
                    out.push(InlineItem::Text {
                        text: text[..split_byte].to_owned(),
                        style: fl_merged,
                        preserve_whitespace: *preserve_whitespace,
                        decorations: fl_dec,
                        inline_opacity: *inline_opacity,
                        link_href: link_href.clone(),
                        struct_node: *struct_node,
                        link_struct_node: *link_struct_node,
                    });
                }
                if split_byte < text.len() {
                    out.push(InlineItem::Text {
                        text: text[split_byte..].to_owned(),
                        style: style.clone(),
                        preserve_whitespace: *preserve_whitespace,
                        decorations: *decorations,
                        inline_opacity: *inline_opacity,
                        link_href: link_href.clone(),
                        struct_node: *struct_node,
                        link_struct_node: *link_struct_node,
                    });
                }
            } else {
                seen_chars += consumed;
                out.push(InlineItem::Text {
                    text: text.clone(),
                    style: fl_merged,
                    preserve_whitespace: *preserve_whitespace,
                    decorations: fl_dec,
                    inline_opacity: *inline_opacity,
                    link_href: link_href.clone(),
                    struct_node: *struct_node,
                    link_struct_node: *link_struct_node,
                });
            }
        } else {
            match item {
                InlineItem::LineBreak { .. } => {
                    // Hard line break terminates the first line immediately.
                    seen_chars = first_line_end_chars;
                }
                InlineItem::FootnoteCall(fn_item) if seen_chars < first_line_end_chars => {
                    let call_text = eval_footnote_pseudo_text(
                        fn_item.call_style.content(),
                        fn_item.ordinal,
                        &fn_item.counter_styles,
                    );
                    seen_chars += call_text.chars().count();
                    prev_was_ws = false;
                }
                InlineItem::ListMarker { text, .. } if seen_chars < first_line_end_chars => {
                    seen_chars += text.chars().count();
                    prev_was_ws = text.ends_with(char::is_whitespace);
                }
                InlineItem::TargetCounter { .. } | InlineItem::Leader { .. }
                    if seen_chars < first_line_end_chars =>
                {
                    prev_was_ws = false;
                }
                _ => {}
            }
            out.push(item.clone());
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use pagedom_css::FontFeatureSetting;

    fn make_text_item(text: &str, style: &ComputedStyle) -> InlineItem {
        InlineItem::Text {
            text: text.to_owned(),
            style: Arc::new(style.clone()),
            preserve_whitespace: false,
            decorations: ActiveDecorations::default(),
            inline_opacity: 1.0,
            link_href: None,
            struct_node: None,
            link_struct_node: None,
        }
    }

    fn test_contexts() -> (ParleyFontContext, LayoutContext<TextBrush>) {
        let mut font_cx = crate::FontContext::new();
        let parley_fcx = font_cx.as_parley_mut().clone();
        (parley_fcx, LayoutContext::new())
    }

    #[test]
    fn build_font_features_maps_variant_numeric_and_allows_override() {
        let mut style = ComputedStyle::default();
        assert_eq!(build_font_features(&style), [] as [FontFeature; 0]);

        style.font_variant_numeric.spacing = Some(NumericSpacing::TabularNums);
        style.font_variant_numeric.figure = Some(NumericFigure::OldstyleNums);
        style.font_variant_numeric.fraction = Some(NumericFraction::DiagonalFractions);
        style.font_variant_numeric.slashed_zero = true;
        style.inherited_rare_mut().font_feature_settings = vec![
            FontFeatureSetting {
                tag: *b"tnum",
                value: 0,
            },
            FontFeatureSetting {
                tag: *b"liga",
                value: 0,
            },
        ];

        let feats = build_font_features(&style);
        assert!(feats.contains(&FontFeature::new(Tag::new(b"tnum"), 0)));
        assert!(feats.contains(&FontFeature::new(Tag::new(b"onum"), 1)));
        assert!(feats.contains(&FontFeature::new(Tag::new(b"frac"), 1)));
        assert!(feats.contains(&FontFeature::new(Tag::new(b"zero"), 1)));
        assert!(feats.contains(&FontFeature::new(Tag::new(b"liga"), 0)));
        assert!(!feats.contains(&FontFeature::new(Tag::new(b"tnum"), 1)));
    }

    #[test]
    fn word_spacing_increases_line_advance() {
        let (mut fcx, mut lcx) = test_contexts();
        let normal = ComputedStyle {
            font_size: Pt(12.0),
            ..ComputedStyle::default()
        };
        let mut spaced = normal.clone();
        spaced.word_spacing = Pt(10.0);

        let lines_normal = shape_inline_items(
            &[make_text_item("one two three", &normal)],
            &normal,
            Pt(400.0),
            &mut fcx,
            &mut lcx,
        );
        let lines_spaced = shape_inline_items(
            &[make_text_item("one two three", &spaced)],
            &spaced,
            Pt(400.0),
            &mut fcx,
            &mut lcx,
        );

        let w_normal = line_right_edge(&lines_normal[0]);
        let w_spaced = line_right_edge(&lines_spaced[0]);
        assert!(
            w_spaced > w_normal + 15.0,
            "expected word-spacing: 10pt to widen 'one two three' by ~20pt (got {w_normal} -> {w_spaced})"
        );
    }

    #[test]
    fn hyphens_none_strips_soft_hyphens_without_breaking() {
        let (mut fcx, mut lcx) = test_contexts();
        let style = ComputedStyle {
            font_size: Pt(12.0),
            hyphens: Hyphens::None,
            ..ComputedStyle::default()
        };

        let lines = shape_inline_items(
            &[make_text_item(
                "doc\u{00AD}u\u{00AD}men\u{00AD}ta\u{00AD}tion",
                &style,
            )],
            &style,
            Pt(60.0),
            &mut fcx,
            &mut lcx,
        );
        assert_eq!(lines.len(), 1);
        let rendered: String = lines[0].runs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(rendered, "documentation");
        assert!(!rendered.contains(SOFT_HYPHEN));
    }

    #[test]
    fn hyphens_auto_splits_overflowing_word_with_visible_hyphen() {
        let (mut fcx, mut lcx) = test_contexts();
        let mut style = ComputedStyle {
            font_size: Pt(12.0),
            hyphens: Hyphens::Auto,
            ..ComputedStyle::default()
        };
        style.inherited_rare_mut().lang = Some(Arc::from("en-US"));

        let lines = shape_inline_items(
            &[make_text_item("internationalization", &style)],
            &style,
            Pt(70.0),
            &mut fcx,
            &mut lcx,
        );
        assert!(
            lines.len() >= 2,
            "expected 'internationalization' to hyphenate across >=2 lines at 70pt, got {}",
            lines.len()
        );
        let first_text: String = lines[0].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(
            first_text.ends_with('-'),
            "expected first broken line to end with '-', got {first_text:?}"
        );
        let joined: String = lines
            .iter()
            .flat_map(|l| l.runs.iter().map(|r| r.text.as_str()))
            .collect();
        assert_eq!(joined.replace('-', ""), "internationalization");
    }

    #[test]
    fn hyphens_manual_breaks_at_soft_hyphen_when_overflowing() {
        let (mut fcx, mut lcx) = test_contexts();
        let style = ComputedStyle {
            font_size: Pt(12.0),
            hyphens: Hyphens::Manual,
            ..ComputedStyle::default()
        };

        let lines = shape_inline_items(
            &[make_text_item(
                "frag\u{00AD}men\u{00AD}ta\u{00AD}tion",
                &style,
            )],
            &style,
            Pt(55.0),
            &mut fcx,
            &mut lcx,
        );
        assert!(lines.len() >= 2);
        let first_text: String = lines[0].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(first_text.ends_with('-'), "got {first_text:?}");
        assert!(!first_text.contains(SOFT_HYPHEN));
    }

    #[test]
    fn text_overflow_ellipsis_truncates_single_line_to_width() {
        let (mut fcx, mut lcx) = test_contexts();
        let style = ComputedStyle {
            font_size: Pt(12.0),
            white_space: WhiteSpace::NoWrap,
            overflow_x: Overflow::Hidden,
            text_overflow: TextOverflow::Ellipsis,
            ..ComputedStyle::default()
        };

        let max_w = Pt(80.0);
        let lines = shape_inline_items(
            &[make_text_item(
                "This is a very long heading that must truncate cleanly",
                &style,
            )],
            &style,
            max_w,
            &mut fcx,
            &mut lcx,
        );
        assert_eq!(lines.len(), 1);
        let text: String = lines[0].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(
            text.ends_with('\u{2026}') || text.ends_with("..."),
            "expected ellipsis suffix, got {text:?}"
        );
        let right = line_right_edge(&lines[0]);
        assert!(
            right <= max_w.raw() + 0.5,
            "expected ellipsized line width ({right}) <= max_width ({})",
            max_w.raw()
        );
    }

    #[test]
    fn first_letter_range_includes_opening_punctuation_and_accent() {
        assert_eq!(split_first_letter_range("Hello"), Some((0, 1)));
        assert_eq!(split_first_letter_range("  “Hello"), Some((2, 6)));
        assert_eq!(split_first_letter_range("e\u{0301}clair"), Some((0, 3)));
        assert_eq!(split_first_letter_range("   "), None);
    }

    #[test]
    fn pseudo_first_letter_and_first_line_style_runs() {
        let (mut fcx, mut lcx) = test_contexts();
        let block = ComputedStyle {
            font_size: Pt(12.0),
            color: Color::BLACK,
            ..ComputedStyle::default()
        };

        let mut fl = block.clone();
        fl.font_size = Pt(28.0);
        fl.color = Color::rgba(200, 0, 0, 255);

        let mut fline = block.clone();
        fline.color = Color::rgba(0, 0, 200, 255);

        let items = [make_text_item(
            "Typography matters across every single paginated line of a book.",
            &block,
        )];
        let entries = shape_inline_entries_with_pseudos(
            &items,
            &block,
            false,
            Pt(140.0),
            Some(&fl),
            Some(&fline),
            &mut fcx,
            &mut lcx,
        );
        assert!(entries.len() >= 2, "expected multi-line wrap");
        let first_run = &entries[0].line.runs[0];
        assert!(first_run.text.starts_with('T'));
        assert_eq!(first_run.color, fl.color);
        assert!((first_run.font_size.raw() - 28.0).abs() < 0.01);
        assert!(entries[0].line.runs.iter().any(|r| r.color == fline.color));
        assert!(entries[1].line.runs.iter().all(|r| r.color == Color::BLACK));
    }

    #[test]
    fn hyphens_auto_handles_non_ascii_french_and_german_words() {
        let (mut fcx, mut lcx) = test_contexts();

        let mut fr_style = ComputedStyle {
            font_size: Pt(12.0),
            hyphens: Hyphens::Auto,
            ..ComputedStyle::default()
        };
        fr_style.inherited_rare_mut().lang = Some(Arc::from("fr-FR"));
        let fr_lines = shape_inline_items(
            &[make_text_item("accessibilité", &fr_style)],
            &fr_style,
            Pt(45.0),
            &mut fcx,
            &mut lcx,
        );
        assert!(
            fr_lines.len() >= 2,
            "expected French 'accessibilité' to hyphenate at 45pt, got {}",
            fr_lines.len()
        );
        let fr_first: String = fr_lines[0].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(fr_first.ends_with('-'), "got {fr_first:?}");
        let fr_joined: String = fr_lines
            .iter()
            .flat_map(|l| l.runs.iter().map(|r| r.text.as_str()))
            .collect();
        assert_eq!(fr_joined.replace('-', ""), "accessibilité");

        let mut de_style = ComputedStyle {
            font_size: Pt(12.0),
            hyphens: Hyphens::Auto,
            ..ComputedStyle::default()
        };
        de_style.inherited_rare_mut().lang = Some(Arc::from("de-DE"));
        let de_lines = shape_inline_items(
            &[make_text_item("Dokumentation", &de_style)],
            &de_style,
            Pt(48.0),
            &mut fcx,
            &mut lcx,
        );
        assert!(
            de_lines.len() >= 2,
            "expected German 'Dokumentation' to hyphenate at 48pt, got {}",
            de_lines.len()
        );
        let de_first: String = de_lines[0].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(de_first.ends_with('-'), "got {de_first:?}");

        // Direct unit check on `measure_hyphen_candidate` with multi-byte German word.
        let sample_run = &de_lines[0].runs[0];
        let adv = measure_hyphen_candidate(sample_run, "Do", 0, "Do-", 5.0);
        assert!(adv.is_finite() && adv > 5.0);
        // Synthetic '-' after multi-byte boundary in "üöäß" must NOT land mid-codepoint.
        let multibyte_lines = shape_inline_items(
            &[make_text_item("présentation", &fr_style)],
            &fr_style,
            Pt(46.0),
            &mut fcx,
            &mut lcx,
        );
        assert!(
            multibyte_lines.len() >= 2,
            "expected 'présentation' to wrap"
        );
        let mb_first: String = multibyte_lines[0]
            .runs
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        assert!(mb_first.ends_with('-'), "got {mb_first:?}");
    }

    #[test]
    fn soft_hyphen_offsets_survive_leading_whitespace_collapse() {
        let (mut fcx, mut lcx) = test_contexts();
        let style = ComputedStyle {
            font_size: Pt(12.0),
            hyphens: Hyphens::Manual,
            ..ComputedStyle::default()
        };

        // Leading newline + indentation before an `&shy;` word must remap cleanly.
        let lines = shape_inline_items(
            &[make_text_item("\n   extra\u{00AD}ordinary\n", &style)],
            &style,
            Pt(50.0),
            &mut fcx,
            &mut lcx,
        );
        assert!(
            lines.len() >= 2,
            "expected indented '&shy;' word to break across >=2 lines, got {}",
            lines.len()
        );
        let first_text: String = lines[0].runs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            first_text, "extra-",
            "expected exact break at &shy;, got {first_text:?}"
        );
        let second_text: String = lines[1].runs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(second_text, "ordinary");

        // Multi-word with collapsed internal whitespace before soft-hyphenated word.
        let remapped =
            remap_soft_hyphen_offsets("  one\n   extraordinary", "one extraordinary", &[14]);
        assert_eq!(remapped, vec![9]);
    }

    #[test]
    fn hyphen_pull_up_respects_indent_and_alignment_without_overlap() {
        let (mut fcx, mut lcx) = test_contexts();
        for align in [TextAlign::Left, TextAlign::Right, TextAlign::Center] {
            let mut style = ComputedStyle {
                font_size: Pt(12.0),
                hyphens: Hyphens::Auto,
                text_align: align,
                ..ComputedStyle::default()
            };
            style.inherited_rare_mut().lang = Some(Arc::from("en-US"));
            style.inherited_rare_mut().text_indent = TextIndent::Length(Pt(24.0));
            let wrap_w = Pt(110.0);
            let lines = shape_inline_items(
                &[make_text_item("Hi internationalization", &style)],
                &style,
                wrap_w,
                &mut fcx,
                &mut lcx,
            );
            assert!(lines.len() >= 2);
            for line in &lines {
                // Runs must be strictly non-overlapping left-to-right.
                for pair in line.runs.windows(2) {
                    let prev_end = pair[0].x_offset.raw() + pair[0].advance.raw();
                    assert!(
                        pair[1].x_offset.raw() + 0.05 >= prev_end,
                        "overlapping runs under {align:?}: {prev_end} > {}",
                        pair[1].x_offset.raw()
                    );
                }
                let right = line_right_edge(line);
                assert!(
                    right <= wrap_w.raw() + 1.0,
                    "line overflowed under {align:?}: {right} > {}",
                    wrap_w.raw()
                );
            }
        }
    }

    #[test]
    fn pseudo_styles_preserve_and_clear_cmyk_and_handle_leading_whitespace() {
        let (mut fcx, mut lcx) = test_contexts();
        let parent_cmyk = pagedom_css::CmykColor::new(0.0, 0.0, 0.0, 1.0);
        let fl_cmyk = pagedom_css::CmykColor::new(0.0, 1.0, 1.0, 0.0);

        let mut block = ComputedStyle {
            font_size: Pt(12.0),
            color: Color::BLACK,
            ..ComputedStyle::default()
        };
        block.inherited_rare_mut().cmyk_color = Some(parent_cmyk);
        let mut fl = block.clone();
        fl.font_size = Pt(24.0);
        fl.color = Color::rgba(255, 0, 0, 255);
        fl.inherited_rare_mut().cmyk_color = Some(fl_cmyk);

        let mut fline = block.clone();
        fline.color = Color::rgba(0, 0, 255, 255);
        // Explicitly override with sRGB (must clear parent `cmyk_color`).
        fline.inherited_rare_mut().cmyk_color = None;

        let items = [make_text_item(
            "\n   Typography matters across every single paginated line of a book.",
            &block,
        )];
        let entries = shape_inline_entries_with_pseudos(
            &items,
            &block,
            false,
            Pt(140.0),
            Some(&fl),
            Some(&fline),
            &mut fcx,
            &mut lcx,
        );
        assert!(entries.len() >= 2);
        let first_run = &entries[0].line.runs[0];
        assert_eq!(first_run.cmyk_color, Some(fl_cmyk));
        // Every remaining run on line 0 must carry `::first-line` color with cleared CMYK.
        let fline_runs: Vec<_> = entries[0]
            .line
            .runs
            .iter()
            .skip(1)
            .filter(|r| !r.text.trim().is_empty())
            .collect();
        assert_ne!(fline_runs, [] as [&ShapedGlyphRun; 0]);
        for run in fline_runs {
            assert_eq!(run.color, fline.color);
            assert_eq!(run.cmyk_color, None);
        }
        // Line 1 keeps parent CMYK untouched.
        assert!(
            entries[1]
                .line
                .runs
                .iter()
                .all(|r| r.cmyk_color == Some(parent_cmyk))
        );
    }

    #[test]
    fn inline_opacity_scales_cmyk_alpha() {
        let (mut fcx, mut lcx) = test_contexts();
        let mut style = ComputedStyle {
            font_size: Pt(12.0),
            color: Color::rgba(0, 0, 0, 255),
            ..ComputedStyle::default()
        };
        style.inherited_rare_mut().cmyk_color =
            Some(pagedom_css::CmykColor::with_alpha(1.0, 0.0, 0.0, 0.0, 0.8));
        let item = InlineItem::Text {
            text: "CMYK".to_owned(),
            style: Arc::new(style.clone()),
            preserve_whitespace: false,
            decorations: ActiveDecorations::default(),
            inline_opacity: 0.5,
            link_href: None,
            struct_node: None,
            link_struct_node: None,
        };
        let lines = shape_inline_items(&[item], &style, Pt(200.0), &mut fcx, &mut lcx);
        let run = &lines[0].runs[0];
        let cmyk = run.cmyk_color.expect("expected cmyk_color on run");
        assert!(
            (cmyk.a - 0.4).abs() < 1e-4,
            "expected cmyk alpha 0.8 * 0.5 = 0.4, got {}",
            cmyk.a
        );
        assert_eq!(run.color.a, 128);
    }

    #[test]
    fn inline_table_interning_preserves_exact_ids_past_hash_threshold() {
        let links: Vec<Option<String>> = (0..24).map(|i| Some(format!("https://ex/{i}"))).collect();
        let mut link_table = Vec::new();
        let mut link_first = [""; INLINE_TABLE_LINEAR_LIMIT];
        let mut link_index = None;
        for (i, href) in links.iter().enumerate() {
            let id = intern_inline_link(
                href.as_deref(),
                &mut link_table,
                &mut link_first,
                &mut link_index,
            );
            assert_eq!(id, u32::try_from(i + 1).unwrap());
            // Consecutive hit fast path.
            assert_eq!(
                intern_inline_link(
                    href.as_deref(),
                    &mut link_table,
                    &mut link_first,
                    &mut link_index,
                ),
                id
            );
        }
        assert!(link_index.is_some());
        for (i, href) in links.iter().enumerate() {
            assert_eq!(
                intern_inline_link(
                    href.as_deref(),
                    &mut link_table,
                    &mut link_first,
                    &mut link_index,
                ),
                u32::try_from(i + 1).unwrap()
            );
        }
        assert_eq!(link_table.len(), 24);

        let decs: Vec<ActiveDecorations> = (0..16_u8)
            .map(|i| ActiveDecorations {
                underline: Some(DecorationSpec {
                    style: TextDecorationStyle::Solid,
                    color: Color::rgba(i, 0, 0, 255),
                    thickness: TextDecorationThickness::Length(Pt(f32::from(i))),
                }),
                overline: None,
                line_through: None,
                underline_offset: TextUnderlineOffset::Auto,
            })
            .collect();
        let mut dec_table = Vec::new();
        let mut dec_index = None;
        for (i, d) in decs.iter().enumerate() {
            assert_eq!(
                intern_inline_decorations(d, &mut dec_table, &mut dec_index),
                u32::try_from(i + 1).unwrap()
            );
        }
        assert!(dec_index.is_some());
        for (i, d) in decs.iter().enumerate() {
            assert_eq!(
                intern_inline_decorations(d, &mut dec_table, &mut dec_index),
                u32::try_from(i + 1).unwrap()
            );
        }
        assert_eq!(dec_table.len(), 16);

        let shadows: Vec<Vec<TextShadow>> = (0..16_u8)
            .map(|i| {
                vec![TextShadow {
                    offset_x: Pt(f32::from(i)),
                    offset_y: Pt(1.0),
                    blur_radius: Pt(0.0),
                    color: Some(Color::rgba(0, i, 0, 255)),
                }]
            })
            .collect();
        let mut shadow_table = Vec::new();
        let mut shadow_index = None;
        for (i, s) in shadows.iter().enumerate() {
            assert_eq!(
                intern_inline_shadows(s, &mut shadow_table, &mut shadow_index),
                u32::try_from(i + 1).unwrap()
            );
        }
        assert!(shadow_index.is_some());
        for (i, s) in shadows.iter().enumerate() {
            assert_eq!(
                intern_inline_shadows(s, &mut shadow_table, &mut shadow_index),
                u32::try_from(i + 1).unwrap()
            );
        }
        assert_eq!(shadow_table.len(), 16);
    }
}
