//! `cssparser`-based stylesheet, `@page`, `@media`, and inline declaration parser.

use std::sync::Arc;

use cssparser::{
    AtRuleParser, BasicParseErrorKind, CowRcStr, DeclarationParser, ParseError, Parser,
    ParserInput, ParserState, QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser,
    StyleSheetParser, Token,
};

use crate::CssParseError;
use crate::container::{
    ContainerQueryClause, ContainerType, parse_container_name, parse_container_prelude,
    parse_container_shorthand, parse_container_type,
};
use crate::modern::{
    BoxDecorationBreak, ColumnCount, ColumnFill, ColumnSpan, FontFeatureSetting,
    FontVariantNumeric, FontVariationSetting, Hyphens, MixBlendMode, PageMarks, RawClipPath,
    RawColumnWidth, RawColumnsShorthand, RawPageBleed, RawTextShadow, TextOverflow,
    parse_box_decoration_break, parse_clip_path, parse_column_count, parse_column_fill,
    parse_column_span, parse_column_width, parse_columns_shorthand, parse_font_feature_settings,
    parse_font_variant_numeric, parse_font_variation_settings, parse_hyphens, parse_mix_blend_mode,
    parse_page_bleed, parse_page_marks, parse_text_overflow, parse_text_shadow, parse_word_spacing,
};
use crate::selector::{Selector, parse_selector_list};
use crate::values::{
    BorderRadiusLengths, BorderShorthand, BoxLengths, ColorValue, FlexShorthand, FontSizeValue,
    GapLengths, Length, LineHeightValue, MarginBoxLengths, MarginLength, RawGridTrackEntry,
    RawGridTrackSize, RawSvgPaint, SizeLength, parse_align_content, parse_align_items,
    parse_align_self, parse_aspect_ratio, parse_bookmark_label, parse_bookmark_level,
    parse_bookmark_state, parse_border_collapse, parse_border_radius, parse_border_shorthand,
    parse_border_spacing, parse_border_style, parse_border_width, parse_box_shorthand,
    parse_box_sizing, parse_break_rule, parse_caption_side, parse_clear_mode, parse_color,
    parse_content_value, parse_counter_ops, parse_direction, parse_display, parse_empty_cells,
    parse_flex_direction, parse_flex_flow, parse_flex_shorthand, parse_flex_wrap, parse_float_mode,
    parse_font_family, parse_font_size, parse_font_style, parse_font_weight, parse_gap,
    parse_gap_single, parse_grid_area, parse_grid_auto_flow, parse_grid_auto_tracks,
    parse_grid_line_placement, parse_grid_line_shorthand, parse_grid_template_areas,
    parse_grid_template_tracks, parse_i32, parse_justify_content, parse_justify_items,
    parse_justify_self, parse_length, parse_letter_spacing, parse_line_clamp, parse_line_height,
    parse_margin_box_shorthand, parse_margin_length, parse_non_negative_f32, parse_object_fit,
    parse_page_property, parse_page_size, parse_position, parse_positive_u16, parse_size_length,
    parse_size_length_or_none, parse_string_set, parse_svg_paint, parse_svg_stroke_width,
    parse_table_layout, parse_text_align, parse_text_transform, parse_two_lengths,
    parse_two_margin_lengths, parse_two_size_lengths, parse_unicode_bidi, parse_vertical_align,
    parse_z_index,
};
use crate::vars::{parser_contains_var, slice_might_contain_var, slice_raw_value_with_important};
use crate::visual::{
    BackgroundClip, BackgroundOrigin, BackgroundRepeat, ListStyleImage, ListStylePosition,
    ListStyleShorthand, ListStyleType, Overflow, OverflowWrap, RawBackgroundImage,
    RawBackgroundPosition, RawBackgroundShorthand, RawBackgroundSize, RawBoxShadow,
    RawTextDecoration, RawTextDecorationThickness, RawTransformOp, RawTransformOrigin,
    TextDecorationLine, TextDecorationStyle, Visibility, WhiteSpace, WordBreak,
    parse_background_clip, parse_background_image_list, parse_background_origin,
    parse_background_repeat, parse_background_shorthand, parse_background_size, parse_box_shadow,
    parse_list_style_image, parse_list_style_position, parse_list_style_shorthand,
    parse_list_style_type, parse_opacity, parse_overflow, parse_overflow_single,
    parse_overflow_wrap, parse_position_2d, parse_text_decoration_line,
    parse_text_decoration_shorthand, parse_text_decoration_style, parse_text_decoration_thickness,
    parse_transform, parse_transform_origin, parse_visibility, parse_white_space, parse_word_break,
};
use crate::{
    AlignContent, AlignItems, AlignSelf, BookmarkLevel, BookmarkState, BorderCollapse, BorderStyle,
    BoxSizing, BreakRule, CaptionSide, ClearMode, ContentItem, ContentValue, Direction, Display,
    FlexDirection, FlexWrap, FloatMode, FontStyle, GridAutoFlow, GridLinePlacement, JustifyContent,
    JustifyItems, JustifySelf, MarginBoxKind, ObjectFit, PageSize, Position, StringSetEntry,
    TableLayout, TextAlign, TextTransform, UnicodeBidi, VerticalAlign, ZIndex,
};

/// Maximum recursion depth for CSS Nesting and nested `@media` / `@supports` / `@layer` blocks.
const MAX_NESTING_DEPTH: usize = 32;

/// One `src` entry inside an `@font-face` rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontFaceSrc {
    /// `url("...") [format("...")]`
    Url { url: String, format: Option<String> },
    /// `local("Font Name")`
    Local(String),
}

/// A parsed CSS `@font-face` rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontFaceRule {
    pub family: String,
    pub sources: Vec<FontFaceSrc>,
    /// Optional `(min_weight, max_weight)` weight descriptor (`100..=900`).
    pub weight: Option<(u16, u16)>,
    pub style: Option<FontStyle>,
}

/// A parsed CSS stylesheet containing style rules, `@page` rules, `@font-face` rules,
/// and declared `@layer` cascade layer names in source order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stylesheet {
    pub rules: Vec<StyleRule>,
    pub page_rules: Vec<PageRule>,
    pub font_faces: Vec<FontFaceRule>,
    pub counter_styles: Vec<crate::CounterStyleRule>,
    pub properties: Vec<crate::PropertyRule>,
    pub layers: Vec<String>,
    next_anon_layer: usize,
}

/// A qualified CSS style rule (`selector, ... { declarations }`).
#[derive(Debug, Clone, PartialEq)]
pub struct StyleRule {
    pub selectors: Vec<Selector>,
    pub declarations: Vec<Declaration>,
    /// Optional cascade layer path (e.g. `"base"` or `"framework.reset"`). `None` means unlayered.
    pub layer: Option<String>,
    /// Optional enclosing `@container` query clauses (outermost first; empty for normal rules).
    pub container_conditions: Vec<ContainerQueryClause>,
}

/// Optional `@page` pseudo-class selector (`:first`, `:left`, `:right`, `:blank`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PagePseudo {
    First,
    Left,
    Right,
    Blank,
}

/// A single `@page` selector such as `@page`, `@page :first`, `@page landscape`, or `@page chapter:left`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageSelector {
    pub name: Option<String>,
    pub pseudos: Vec<PagePseudo>,
}

impl PageSelector {
    /// CSS Paged Media Level 3 §6.2 specificity `(named, first_or_blank, left_or_right)`.
    #[must_use]
    pub fn specificity(&self) -> (u16, u16, u16) {
        let named = u16::from(self.name.is_some());
        let mut first_blank = 0_u16;
        let mut left_right = 0_u16;
        for pseudo in &self.pseudos {
            match pseudo {
                PagePseudo::First | PagePseudo::Blank => {
                    first_blank = first_blank.saturating_add(1);
                }
                PagePseudo::Left | PagePseudo::Right => {
                    left_right = left_right.saturating_add(1);
                }
            }
        }
        (named, first_blank, left_right)
    }

    /// Returns `true` if this selector matches the given 1-based page number, optional named page, and blank flag.
    #[must_use]
    pub fn matches(&self, page_number: usize, page_name: Option<&str>, is_blank: bool) -> bool {
        if let Some(expected) = &self.name
            && page_name != Some(expected.as_str())
        {
            return false;
        }
        for pseudo in &self.pseudos {
            let ok = match pseudo {
                PagePseudo::First => page_number == 1,
                PagePseudo::Left => page_number % 2 == 0,
                PagePseudo::Right => page_number % 2 == 1,
                PagePseudo::Blank => is_blank,
            };
            if !ok {
                return false;
            }
        }
        true
    }
}

/// A nested `@page` margin box rule (e.g. `@top-left { content: "Header"; }`).
#[derive(Debug, Clone, PartialEq)]
pub struct MarginBoxRule {
    pub kind: MarginBoxKind,
    pub declarations: Vec<Declaration>,
}

/// A single `@page` geometry/pre-press descriptor stored in declaration order
/// so literal vs deferred `var()` descriptors and `!important` flags cascade accurately.
#[derive(Debug, Clone, PartialEq)]
pub struct PageGeometryDecl {
    pub value: PageGeometryValue,
    pub important: bool,
}

/// Payload of a [`PageGeometryDecl`].
#[derive(Debug, Clone, PartialEq)]
pub enum PageGeometryValue {
    Size(PageSize),
    Margin(BoxLengths),
    MarginTop(Length),
    MarginRight(Length),
    MarginBottom(Length),
    MarginLeft(Length),
    Bleed(RawPageBleed),
    Marks(PageMarks),
    DeferredVar { name: String, raw_value: String },
}

/// A parsed `@page` rule with selectors, page geometry, pre-press descriptors,
/// page-context declarations, margin boxes, and optional `@footnote` area declarations.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageRule {
    pub selectors: Vec<PageSelector>,
    pub size: Option<PageSize>,
    pub margin_top: Option<Length>,
    pub margin_right: Option<Length>,
    pub margin_bottom: Option<Length>,
    pub margin_left: Option<Length>,
    pub bleed: Option<RawPageBleed>,
    pub marks: Option<PageMarks>,
    pub geometry_decls: Vec<PageGeometryDecl>,
    pub layer: Option<String>,
    pub declarations: Vec<Declaration>,
    pub margin_boxes: Vec<MarginBoxRule>,
    pub footnote_area: Vec<Declaration>,
}

/// A parsed CSS property declaration with its `!important` flag.
#[derive(Debug, Clone, PartialEq)]
pub struct Declaration {
    pub property: Property,
    pub important: bool,
}

/// Supported CSS properties.
#[derive(Debug, Clone, PartialEq)]
pub enum Property {
    Display(Display),
    BoxSizing(BoxSizing),
    Width(SizeLength),
    Height(SizeLength),
    MinWidth(SizeLength),
    MaxWidth(SizeLength),
    MinHeight(SizeLength),
    MaxHeight(SizeLength),
    AspectRatio(Option<f32>),
    Color(ColorValue),
    BackgroundColor(ColorValue),
    BackgroundImage(Vec<RawBackgroundImage>),
    BackgroundSize(RawBackgroundSize),
    BackgroundPosition(RawBackgroundPosition),
    BackgroundRepeat(BackgroundRepeat),
    BackgroundClip(BackgroundClip),
    Background(Box<RawBackgroundShorthand>),
    BoxShadow(Vec<RawBoxShadow>),
    Opacity(f32),
    Visibility(Visibility),
    Overflow(Overflow, Overflow),
    OverflowX(Overflow),
    OverflowY(Overflow),
    Transform(Vec<RawTransformOp>),
    TransformOrigin(RawTransformOrigin),
    FontFamily(Arc<[String]>),
    FontSize(FontSizeValue),
    FontWeight(u16),
    FontStyle(FontStyle),
    LineHeight(LineHeightValue),
    LetterSpacing(Length),
    Direction(Direction),
    UnicodeBidi(UnicodeBidi),
    TextAlign(TextAlign),
    TextAlignLast(crate::TextAlignLast),
    TextUnderlineOffset(RawTextUnderlineOffset),
    TabSize(RawTabSize),
    TextTransform(TextTransform),
    TextDecoration(RawTextDecoration),
    TextDecorationLine(TextDecorationLine),
    TextDecorationStyle(TextDecorationStyle),
    TextDecorationColor(ColorValue),
    TextDecorationThickness(RawTextDecorationThickness),
    WhiteSpace(WhiteSpace),
    OverflowWrap(OverflowWrap),
    WordBreak(WordBreak),
    TextIndent(Length),
    ListStyle(ListStyleShorthand),
    ListStyleType(ListStyleType),
    ListStylePosition(ListStylePosition),
    ListStyleImage(ListStyleImage),
    VerticalAlign(VerticalAlign),
    Margin(Box<MarginBoxLengths>),
    MarginTop(MarginLength),
    MarginRight(MarginLength),
    MarginBottom(MarginLength),
    MarginLeft(MarginLength),
    MarginInlineStart(MarginLength),
    MarginInlineEnd(MarginLength),
    MarginBlockStart(MarginLength),
    MarginBlockEnd(MarginLength),
    Padding(Box<BoxLengths>),
    PaddingTop(Length),
    PaddingRight(Length),
    PaddingBottom(Length),
    PaddingLeft(Length),
    PaddingInlineStart(Length),
    PaddingInlineEnd(Length),
    PaddingBlockStart(Length),
    PaddingBlockEnd(Length),
    Border(Box<BorderShorthand>),
    BorderTop(Box<BorderShorthand>),
    BorderRight(Box<BorderShorthand>),
    BorderBottom(Box<BorderShorthand>),
    BorderLeft(Box<BorderShorthand>),
    BorderInlineStart(Box<BorderShorthand>),
    BorderInlineEnd(Box<BorderShorthand>),
    BorderWidth(Box<BoxLengths>),
    BorderTopWidth(Length),
    BorderRightWidth(Length),
    BorderBottomWidth(Length),
    BorderLeftWidth(Length),
    BorderStyle(BorderStyle),
    BorderTopStyle(BorderStyle),
    BorderRightStyle(BorderStyle),
    BorderBottomStyle(BorderStyle),
    BorderLeftStyle(BorderStyle),
    BorderColor(ColorValue),
    BorderTopColor(ColorValue),
    BorderRightColor(ColorValue),
    BorderBottomColor(ColorValue),
    BorderLeftColor(ColorValue),
    BorderRadius(Box<BorderRadiusLengths>),
    BorderTopLeftRadius(Length),
    BorderTopRightRadius(Length),
    BorderBottomRightRadius(Length),
    BorderBottomLeftRadius(Length),
    BorderCollapse(BorderCollapse),
    BorderSpacing(Length, Length),
    TableLayout(TableLayout),
    CaptionSide(CaptionSide),
    FlexDirection(FlexDirection),
    FlexWrap(FlexWrap),
    FlexFlow(Option<FlexDirection>, Option<FlexWrap>),
    FlexGrow(f32),
    FlexShrink(f32),
    FlexBasis(SizeLength),
    Flex(FlexShorthand),
    JustifyContent(JustifyContent),
    AlignItems(AlignItems),
    AlignSelf(AlignSelf),
    AlignContent(AlignContent),
    JustifyItems(JustifyItems),
    JustifySelf(JustifySelf),
    Gap(GapLengths),
    RowGap(Length),
    ColumnGap(Length),
    Order(i32),
    GridTemplateColumns(Vec<RawGridTrackEntry>),
    GridTemplateRows(Vec<RawGridTrackEntry>),
    GridAutoColumns(Vec<RawGridTrackSize>),
    GridAutoRows(Vec<RawGridTrackSize>),
    GridAutoFlow(GridAutoFlow),
    GridColumn(GridLinePlacement, GridLinePlacement),
    GridColumnStart(GridLinePlacement),
    GridColumnEnd(GridLinePlacement),
    GridRow(GridLinePlacement, GridLinePlacement),
    GridRowStart(GridLinePlacement),
    GridRowEnd(GridLinePlacement),
    ObjectFit(ObjectFit),
    ObjectPosition(RawBackgroundPosition),
    Page(Option<String>),
    Position(Position),
    Top(SizeLength),
    Right(SizeLength),
    Bottom(SizeLength),
    Left(SizeLength),
    Inset(Box<MarginBoxLengths>),
    ZIndex(ZIndex),
    Float(FloatMode),
    Clear(ClearMode),
    StringSet(Vec<StringSetEntry>),
    Content(ContentValue),
    BookmarkLevel(BookmarkLevel),
    BookmarkLabel(Option<Vec<ContentItem>>),
    BookmarkState(BookmarkState),
    CounterReset(Vec<(String, i32)>),
    CounterIncrement(Vec<(String, i32)>),
    BreakBefore(BreakRule),
    BreakAfter(BreakRule),
    BreakInside(BreakRule),
    Orphans(u16),
    Widows(u16),
    // v0.3.0 properties:
    ColumnCount(ColumnCount),
    ColumnWidth(RawColumnWidth),
    Columns(RawColumnsShorthand),
    ColumnRule(Box<BorderShorthand>),
    ColumnRuleWidth(Length),
    ColumnRuleStyle(BorderStyle),
    ColumnRuleColor(ColorValue),
    ColumnSpan(ColumnSpan),
    ColumnFill(ColumnFill),
    Hyphens(Hyphens),
    FontFeatureSettings(Vec<FontFeatureSetting>),
    FontVariantNumeric(FontVariantNumeric),
    WordSpacing(Length),
    BoxDecorationBreak(BoxDecorationBreak),
    TextOverflow(TextOverflow),
    Outline(Box<BorderShorthand>),
    OutlineWidth(Length),
    OutlineStyle(BorderStyle),
    OutlineColor(ColorValue),
    OutlineOffset(Length),
    ClipPath(Box<RawClipPath>),
    // v0.4.0 properties:
    MixBlendMode(MixBlendMode),
    TextShadow(Vec<RawTextShadow>),
    FontVariationSettings(Vec<FontVariationSetting>),
    // v0.7.0 container query, grid areas & logical properties:
    ContainerType(ContainerType),
    ContainerName(Vec<String>),
    Container(Vec<String>, ContainerType),
    GridTemplateAreas(crate::GridTemplateAreas),
    GridArea(crate::GridAreaValue),
    MarginInline(MarginLength, MarginLength),
    MarginBlock(MarginLength, MarginLength),
    PaddingInline(Length, Length),
    PaddingBlock(Length, Length),
    InsetInline(SizeLength, SizeLength),
    InsetInlineStart(SizeLength),
    InsetInlineEnd(SizeLength),
    InsetBlock(SizeLength, SizeLength),
    InsetBlockStart(SizeLength),
    InsetBlockEnd(SizeLength),
    BorderInline(Box<BorderShorthand>),
    BorderBlock(Box<BorderShorthand>),
    BorderBlockStart(Box<BorderShorthand>),
    BorderBlockEnd(Box<BorderShorthand>),
    BorderInlineWidth(Length),
    BorderBlockWidth(Length),
    BorderInlineStartWidth(Length),
    BorderInlineEndWidth(Length),
    BorderBlockStartWidth(Length),
    BorderBlockEndWidth(Length),
    BorderInlineStyle(BorderStyle),
    BorderBlockStyle(BorderStyle),
    BorderInlineStartStyle(BorderStyle),
    BorderInlineEndStyle(BorderStyle),
    BorderBlockStartStyle(BorderStyle),
    BorderBlockEndStyle(BorderStyle),
    BorderInlineColor(ColorValue),
    BorderBlockColor(ColorValue),
    BorderInlineStartColor(ColorValue),
    BorderInlineEndColor(ColorValue),
    BorderBlockStartColor(ColorValue),
    BorderBlockEndColor(ColorValue),
    BorderStartStartRadius(Length),
    BorderStartEndRadius(Length),
    BorderEndStartRadius(Length),
    BorderEndEndRadius(Length),
    SvgFill(RawSvgPaint),
    SvgStroke(RawSvgPaint),
    SvgStrokeWidth(Length),
    SvgFillOpacity(f32),
    SvgStrokeOpacity(f32),
    EmptyCells(crate::EmptyCells),
    LineClamp(Option<u32>),
    BackgroundOrigin(BackgroundOrigin),
    // v0.8.0 properties:
    ColorScheme(crate::ColorScheme),
    Translate(Option<(Length, Length)>),
    Scale(Option<(f32, f32)>),
    Rotate(Option<f32>),
    Filter(Vec<crate::RawFilterOp>),
    PlaceItems(AlignItems, JustifyItems),
    PlaceContent(AlignContent, JustifyContent),
    PlaceSelf(AlignSelf, JustifySelf),
    TextWrap(crate::TextWrapMode, crate::TextWrapStyle),
    TextWrapMode(crate::TextWrapMode),
    TextWrapStyle(crate::TextWrapStyle),
    /// A CSS custom property declaration (`--name: <raw value>`).
    Custom {
        name: String,
        value: String,
    },
    /// A standard property declaration containing `var(...)`, deferred until cascade substitution.
    DeferredVar {
        name: String,
        raw_value: String,
    },
}

/// Parses a CSS stylesheet string into a [`Stylesheet`], tolerating unknown rules/properties
/// per CSS Syntax Module Level 3 error recovery.
#[must_use]
pub fn parse_stylesheet(css: &str) -> Stylesheet {
    let mut sheet = Stylesheet::default();
    parse_stylesheet_into(css, &mut sheet);
    sheet
}

/// Appends parsed rules from `css` into an existing [`Stylesheet`].
pub fn parse_stylesheet_into(css: &str, sheet: &mut Stylesheet) {
    let mut input = ParserInput::new(css);
    let mut parser = Parser::new(&mut input);
    parse_top_level_rules(&mut parser, sheet, None, 0);
}

/// Parses an HTML inline `style="..."` attribute into a list of [`Declaration`]s.
#[must_use]
pub fn parse_inline_declarations(style_attr: &str) -> Vec<Declaration> {
    let mut input = ParserInput::new(style_attr);
    let mut parser = Parser::new(&mut input);
    parse_declaration_block(&mut parser)
}

fn register_layer(layers: &mut Vec<String>, prefix: Option<&str>, raw_name: &str) -> String {
    let full = match prefix {
        Some(p) => format!("{p}.{raw_name}"),
        None => raw_name.to_string(),
    };
    // Ensure every ancestor prefix exists in first-declared order (e.g. `a`, then `a.b`, then `a.b.c`).
    let mut accum = String::new();
    for part in full.split('.') {
        if !accum.is_empty() {
            accum.push('.');
        }
        accum.push_str(part);
        if !layers.iter().any(|existing| existing == &accum) {
            layers.push(accum.clone());
        }
    }
    full
}

fn alloc_anon_layer(
    layers: &mut Vec<String>,
    next_anon_layer: &mut usize,
    prefix: Option<&str>,
) -> String {
    let id = *next_anon_layer;
    *next_anon_layer = next_anon_layer.saturating_add(1);
    let anon = format!("\0anon_{id}");
    register_layer(layers, prefix, &anon)
}

fn parse_layer_name(input: &mut Parser<'_, '_>) -> Result<String, ()> {
    input.skip_whitespace();
    let first = input.expect_ident().map_err(|_| ())?.to_string();
    let mut name = first;
    loop {
        let state = input.state();
        if let Ok(Token::Delim('.')) = input.next_including_whitespace() {
            match input.next_including_whitespace() {
                Ok(Token::Ident(seg)) => {
                    name.push('.');
                    name.push_str(seg);
                }
                _ => return Err(()),
            }
        } else {
            input.reset(&state);
            break;
        }
    }
    Ok(name)
}

fn parse_layer_prelude(input: &mut Parser<'_, '_>) -> Result<AtRulePrelude, ()> {
    input.skip_whitespace();
    if input.is_exhausted() {
        return Ok(AtRulePrelude::LayerBlockAnon);
    }
    let first = parse_layer_name(input)?;
    input.skip_whitespace();
    if input.is_exhausted() {
        return Ok(AtRulePrelude::LayerSingle(first));
    }
    let mut names = vec![first];
    while input.try_parse(Parser::expect_comma).is_ok() {
        names.push(parse_layer_name(input)?);
    }
    input.skip_whitespace();
    if !input.is_exhausted() {
        return Err(());
    }
    Ok(AtRulePrelude::LayerStmt(names))
}

fn parse_supports_condition(input: &mut Parser<'_, '_>, depth: usize) -> bool {
    if depth >= MAX_NESTING_DEPTH {
        return false;
    }
    input.skip_whitespace();
    if input.try_parse(|p| p.expect_ident_matching("not")).is_ok() {
        let val = parse_supports_in_parens(input, depth + 1);
        input.skip_whitespace();
        if !input.is_exhausted() {
            return false;
        }
        return val.is_some_and(|b| !b);
    }

    let Some(mut acc) = parse_supports_in_parens(input, depth + 1) else {
        return false;
    };
    let mut op_kind: Option<bool> = None; // Some(true) = and, Some(false) = or
    loop {
        input.skip_whitespace();
        if input.is_exhausted() {
            break;
        }
        let is_and = if input.try_parse(|p| p.expect_ident_matching("and")).is_ok() {
            true
        } else if input.try_parse(|p| p.expect_ident_matching("or")).is_ok() {
            false
        } else {
            return false;
        };
        if let Some(prev) = op_kind
            && prev != is_and
        {
            // Mixing `and` and `or` without parentheses is invalid per CSS Conditional 3.
            return false;
        }
        op_kind = Some(is_and);
        let Some(rhs) = parse_supports_in_parens(input, depth + 1) else {
            return false;
        };
        acc = if is_and { acc && rhs } else { acc || rhs };
    }
    acc
}

fn parse_supports_in_parens(input: &mut Parser<'_, '_>, depth: usize) -> Option<bool> {
    if depth >= MAX_NESTING_DEPTH {
        return None;
    }
    input.skip_whitespace();
    let token = input.next().ok()?.clone();
    match token {
        Token::ParenthesisBlock => input
            .parse_nested_block(|nested| {
                nested.skip_whitespace();
                // Try parenthesized condition (`not ...`, nested `(...)`, `selector(...)`) first.
                let state = nested.state();
                let starts_with_cond = match nested.next() {
                    Ok(Token::ParenthesisBlock) => true,
                    Ok(Token::Function(f)) if f.eq_ignore_ascii_case("selector") => true,
                    _ => {
                        nested.reset(&state);
                        nested.try_parse(|p| p.expect_ident_matching("not")).is_ok()
                    }
                };
                nested.reset(&state);
                let result = if starts_with_cond {
                    parse_supports_condition(nested, depth + 1)
                } else {
                    supports_declaration(nested)
                };
                // `cssparser::parse_nested_block` treats unconsumed tokens as an error,
                // so drain the block so failed declarations evaluate to `Some(false)`.
                while nested.next().is_ok() {}
                Ok::<bool, ParseError<'_, ()>>(result)
            })
            .ok(),
        Token::Function(func) if func.eq_ignore_ascii_case("selector") => input
            .parse_nested_block(|nested| {
                let ok = parse_selector_list(nested).is_ok_and(|list| {
                    list.len() == 1 && {
                        nested.skip_whitespace();
                        nested.is_exhausted()
                    }
                });
                while nested.next().is_ok() {}
                Ok::<bool, ParseError<'_, ()>>(ok)
            })
            .ok(),
        _ => None,
    }
}

fn supports_declaration(input: &mut Parser<'_, '_>) -> bool {
    input.skip_whitespace();
    let Ok(prop_name) = input.expect_ident_cloned() else {
        return false;
    };
    if input.expect_colon().is_err() {
        return false;
    }
    input.skip_whitespace();
    if input.is_exhausted() {
        return false;
    }
    if prop_name.starts_with("--") {
        while input.next().is_ok() {}
        return true;
    }
    let lower = prop_name.to_ascii_lowercase();
    if parser_contains_var(input) {
        while input.next().is_ok() {}
        return is_supported_property_name(&lower);
    }
    let ok = parse_property(&lower, input).is_ok();
    input.skip_whitespace();
    ok && input.is_exhausted()
}

fn parse_top_level_rules(
    parser: &mut Parser<'_, '_>,
    sheet: &mut Stylesheet,
    layer_prefix: Option<&str>,
    depth: usize,
) {
    if depth >= MAX_NESTING_DEPTH {
        return;
    }
    let mut rule_parser = TopLevelRuleParser {
        layer_prefix,
        layers: &mut sheet.layers,
        next_anon_layer: &mut sheet.next_anon_layer,
        depth,
    };
    let iter = StyleSheetParser::new(parser, &mut rule_parser);
    for parsed in iter.flatten() {
        match parsed {
            TopLevelRule::Empty => {}
            TopLevelRule::StyleRules(rules) => sheet.rules.extend(rules),
            TopLevelRule::Page(page) => sheet.page_rules.push(page),
            TopLevelRule::FontFace(ff) => {
                if !ff.family.is_empty() && !ff.sources.is_empty() {
                    sheet.font_faces.push(ff);
                }
            }
            TopLevelRule::CounterStyle(cs) => {
                sheet.counter_styles.push(cs);
            }
            TopLevelRule::Property(prop) => {
                sheet.properties.push(prop);
            }
            TopLevelRule::NestedSheet(nested) => {
                sheet.rules.extend(nested.rules);
                sheet.page_rules.extend(nested.page_rules);
                sheet.font_faces.extend(nested.font_faces);
                sheet.counter_styles.extend(nested.counter_styles);
                sheet.properties.extend(nested.properties);
            }
        }
    }
}

enum TopLevelRule {
    Empty,
    StyleRules(Vec<StyleRule>),
    Page(PageRule),
    FontFace(FontFaceRule),
    CounterStyle(crate::CounterStyleRule),
    Property(crate::PropertyRule),
    NestedSheet(Stylesheet),
}

enum AtRulePrelude {
    Page(Vec<PageSelector>),
    FontFace,
    CounterStyle(String),
    Property(String),
    Media { matches_print: bool },
    Supports { matches: bool },
    Container(ContainerQueryClause),
    LayerStmt(Vec<String>),
    LayerSingle(String),
    LayerBlockAnon,
}

struct TopLevelRuleParser<'a> {
    layer_prefix: Option<&'a str>,
    layers: &'a mut Vec<String>,
    next_anon_layer: &'a mut usize,
    depth: usize,
}

impl<'i> QualifiedRuleParser<'i> for TopLevelRuleParser<'_> {
    type Prelude = (Vec<Selector>, String);
    type QualifiedRule = TopLevelRule;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        let start = input.position();
        let selectors = parse_selector_list(input).map_err(|_| input.new_custom_error(()))?;
        let raw = input.slice_from(start).trim().to_string();
        Ok((selectors, raw))
    }

    fn parse_block<'t>(
        &mut self,
        (selectors, raw): Self::Prelude,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::QualifiedRule, ParseError<'i, Self::Error>> {
        let mut rules = Vec::new();
        parse_style_body(
            input,
            &selectors,
            &raw,
            self.layer_prefix,
            self.layers,
            self.next_anon_layer,
            self.depth,
            &mut rules,
        );
        Ok(TopLevelRule::StyleRules(rules))
    }
}

impl<'i> AtRuleParser<'i> for TopLevelRuleParser<'_> {
    type Prelude = AtRulePrelude;
    type AtRule = TopLevelRule;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        if name.eq_ignore_ascii_case("page") {
            let selectors = parse_page_prelude(input).map_err(|()| input.new_custom_error(()))?;
            Ok(AtRulePrelude::Page(selectors))
        } else if name.eq_ignore_ascii_case("font-face") {
            input.skip_whitespace();
            if !input.is_exhausted() {
                return Err(input.new_custom_error(()));
            }
            Ok(AtRulePrelude::FontFace)
        } else if name.eq_ignore_ascii_case("counter-style") {
            let cs_name = input.expect_ident_cloned()?;
            input.skip_whitespace();
            if !input.is_exhausted() {
                return Err(input.new_custom_error(()));
            }
            Ok(AtRulePrelude::CounterStyle(cs_name.to_string()))
        } else if name.eq_ignore_ascii_case("property") {
            let prop_name = input.expect_ident_cloned()?;
            if !prop_name.starts_with("--") || prop_name.len() <= 2 {
                return Err(input.new_custom_error(()));
            }
            input.skip_whitespace();
            if !input.is_exhausted() {
                return Err(input.new_custom_error(()));
            }
            Ok(AtRulePrelude::Property(prop_name.to_string()))
        } else if name.eq_ignore_ascii_case("media") {
            let matches_print = parse_media_matches_print(input);
            Ok(AtRulePrelude::Media { matches_print })
        } else if name.eq_ignore_ascii_case("supports") {
            let matches = parse_supports_condition(input, self.depth);
            while input.next().is_ok() {}
            Ok(AtRulePrelude::Supports { matches })
        } else if name.eq_ignore_ascii_case("container") {
            let clause = parse_container_prelude(input).map_err(|_| input.new_custom_error(()))?;
            Ok(AtRulePrelude::Container(clause))
        } else if name.eq_ignore_ascii_case("layer") {
            parse_layer_prelude(input).map_err(|()| input.new_custom_error(()))
        } else {
            Err(input.new_error(BasicParseErrorKind::AtRuleInvalid(name)))
        }
    }

    fn rule_without_block(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
    ) -> Result<Self::AtRule, ()> {
        match prelude {
            AtRulePrelude::LayerStmt(names) => {
                for name in names {
                    let _ = register_layer(self.layers, self.layer_prefix, &name);
                }
                Ok(TopLevelRule::Empty)
            }
            AtRulePrelude::LayerSingle(name) => {
                let _ = register_layer(self.layers, self.layer_prefix, &name);
                Ok(TopLevelRule::Empty)
            }
            _ => Err(()),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn parse_block<'t>(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::AtRule, ParseError<'i, Self::Error>> {
        match prelude {
            AtRulePrelude::Page(selectors) => {
                let mut page_rule = PageRule {
                    selectors,
                    layer: self.layer_prefix.map(ToString::to_string),
                    ..PageRule::default()
                };
                let mut decl_parser = PageBodyParser;
                let iter = RuleBodyParser::new(input, &mut decl_parser);
                for item in iter.flatten() {
                    match item {
                        PageDescriptor::Geometry(decl) => {
                            if let PageGeometryValue::Size(size) = &decl.value {
                                page_rule.size = Some(*size);
                            } else if let PageGeometryValue::Margin(box_len) = &decl.value {
                                page_rule.margin_top = Some(box_len.top.clone());
                                page_rule.margin_right = Some(box_len.right.clone());
                                page_rule.margin_bottom = Some(box_len.bottom.clone());
                                page_rule.margin_left = Some(box_len.left.clone());
                            } else if let PageGeometryValue::MarginTop(v) = &decl.value {
                                page_rule.margin_top = Some(v.clone());
                            } else if let PageGeometryValue::MarginRight(v) = &decl.value {
                                page_rule.margin_right = Some(v.clone());
                            } else if let PageGeometryValue::MarginBottom(v) = &decl.value {
                                page_rule.margin_bottom = Some(v.clone());
                            } else if let PageGeometryValue::MarginLeft(v) = &decl.value {
                                page_rule.margin_left = Some(v.clone());
                            } else if let PageGeometryValue::Bleed(b) = &decl.value {
                                page_rule.bleed = Some(b.clone());
                            } else if let PageGeometryValue::Marks(m) = &decl.value {
                                page_rule.marks = Some(*m);
                            }
                            page_rule.geometry_decls.push(decl);
                        }
                        PageDescriptor::StyleDecl(decl) => page_rule.declarations.push(decl),
                        PageDescriptor::MarginBox(mbox) => page_rule.margin_boxes.push(mbox),
                        PageDescriptor::FootnoteArea(decls) => {
                            page_rule.footnote_area.extend(decls);
                        }
                        PageDescriptor::IgnoredMarginBox => {}
                    }
                }
                Ok(TopLevelRule::Page(page_rule))
            }
            AtRulePrelude::FontFace => {
                let mut rule = FontFaceRule::default();
                let mut decl_parser = FontFaceBodyParser;
                let iter = RuleBodyParser::new(input, &mut decl_parser);
                for item in iter.flatten() {
                    match item {
                        FontFaceDescriptor::Family(f) => rule.family = f,
                        FontFaceDescriptor::Src(srcs) => rule.sources = srcs,
                        FontFaceDescriptor::Weight(w) => rule.weight = Some(w),
                        FontFaceDescriptor::Style(s) => rule.style = Some(s),
                    }
                }
                Ok(TopLevelRule::FontFace(rule))
            }
            AtRulePrelude::CounterStyle(cs_name) => {
                let layer = self.layer_prefix.map(ToString::to_string);
                let cs = crate::counter_style::parse_counter_style_block(cs_name, layer, input);
                Ok(TopLevelRule::CounterStyle(cs))
            }
            AtRulePrelude::Property(prop_name) => {
                if let Some(prop) = crate::property::parse_property_block(prop_name, input) {
                    Ok(TopLevelRule::Property(prop))
                } else {
                    Ok(TopLevelRule::Empty)
                }
            }
            AtRulePrelude::Media { matches_print } => {
                let mut nested = Stylesheet::default();
                if matches_print {
                    let mut tmp = Stylesheet {
                        layers: std::mem::take(self.layers),
                        next_anon_layer: *self.next_anon_layer,
                        ..Stylesheet::default()
                    };
                    parse_top_level_rules(input, &mut tmp, self.layer_prefix, self.depth + 1);
                    *self.layers = tmp.layers;
                    *self.next_anon_layer = tmp.next_anon_layer;
                    nested.rules = tmp.rules;
                    nested.page_rules = tmp.page_rules;
                    nested.font_faces = tmp.font_faces;
                    nested.counter_styles = tmp.counter_styles;
                    nested.properties = tmp.properties;
                }
                Ok(TopLevelRule::NestedSheet(nested))
            }
            AtRulePrelude::Supports { matches } => {
                let mut nested = Stylesheet::default();
                if matches {
                    let mut tmp = Stylesheet {
                        layers: std::mem::take(self.layers),
                        next_anon_layer: *self.next_anon_layer,
                        ..Stylesheet::default()
                    };
                    parse_top_level_rules(input, &mut tmp, self.layer_prefix, self.depth + 1);
                    *self.layers = tmp.layers;
                    *self.next_anon_layer = tmp.next_anon_layer;
                    nested.rules = tmp.rules;
                    nested.page_rules = tmp.page_rules;
                    nested.font_faces = tmp.font_faces;
                    nested.counter_styles = tmp.counter_styles;
                    nested.properties = tmp.properties;
                }
                Ok(TopLevelRule::NestedSheet(nested))
            }
            AtRulePrelude::Container(clause) => {
                let mut tmp = Stylesheet {
                    layers: std::mem::take(self.layers),
                    next_anon_layer: *self.next_anon_layer,
                    ..Stylesheet::default()
                };
                parse_top_level_rules(input, &mut tmp, self.layer_prefix, self.depth + 1);
                *self.layers = tmp.layers;
                *self.next_anon_layer = tmp.next_anon_layer;
                for rule in &mut tmp.rules {
                    rule.container_conditions.insert(0, clause.clone());
                }
                Ok(TopLevelRule::NestedSheet(Stylesheet {
                    rules: tmp.rules,
                    page_rules: Vec::new(),
                    font_faces: Vec::new(),
                    counter_styles: Vec::new(),
                    properties: Vec::new(),
                    layers: Vec::new(),
                    next_anon_layer: 0,
                }))
            }
            AtRulePrelude::LayerSingle(name) => {
                let full_layer = register_layer(self.layers, self.layer_prefix, &name);
                let mut tmp = Stylesheet {
                    layers: std::mem::take(self.layers),
                    next_anon_layer: *self.next_anon_layer,
                    ..Stylesheet::default()
                };
                parse_top_level_rules(input, &mut tmp, Some(&full_layer), self.depth + 1);
                *self.layers = tmp.layers;
                *self.next_anon_layer = tmp.next_anon_layer;
                Ok(TopLevelRule::NestedSheet(Stylesheet {
                    rules: tmp.rules,
                    page_rules: tmp.page_rules,
                    font_faces: tmp.font_faces,
                    counter_styles: tmp.counter_styles,
                    properties: tmp.properties,
                    layers: Vec::new(),
                    next_anon_layer: 0,
                }))
            }
            AtRulePrelude::LayerBlockAnon => {
                let full_layer =
                    alloc_anon_layer(self.layers, self.next_anon_layer, self.layer_prefix);
                let mut tmp = Stylesheet {
                    layers: std::mem::take(self.layers),
                    next_anon_layer: *self.next_anon_layer,
                    ..Stylesheet::default()
                };
                parse_top_level_rules(input, &mut tmp, Some(&full_layer), self.depth + 1);
                *self.layers = tmp.layers;
                *self.next_anon_layer = tmp.next_anon_layer;
                Ok(TopLevelRule::NestedSheet(Stylesheet {
                    rules: tmp.rules,
                    page_rules: tmp.page_rules,
                    font_faces: tmp.font_faces,
                    counter_styles: tmp.counter_styles,
                    properties: tmp.properties,
                    layers: Vec::new(),
                    next_anon_layer: 0,
                }))
            }
            AtRulePrelude::LayerStmt(_) => Err(input.new_custom_error(())),
        }
    }
}

/// Builds the CSS Nesting `&` replacement reference for a parent rule.
///
/// Always wraps in `:is(...)` per CSS Nesting Level 1 so single-tag parents
/// never glue into invalid compounds (e.g. `div { .active& {} }` -> `.active:is(div)`).
fn build_parent_ref(parent_selectors: &[Selector], parent_raw: &str) -> String {
    let trimmed = parent_raw.trim();
    if parent_selectors.iter().any(|s| s.pseudo_element.is_some()) {
        // Per CSS Nesting, `&` does not match pseudo-elements.
        let parts = split_top_level_selectors(trimmed);
        let kept: Vec<&str> = parts
            .into_iter()
            .zip(parent_selectors.iter())
            .filter_map(|(raw, sel)| sel.pseudo_element.is_none().then_some(raw))
            .collect();
        format!(":is({})", kept.join(", "))
    } else {
        format!(":is({trimmed})")
    }
}

fn split_top_level_selectors(raw: &str) -> Vec<&str> {
    let mut input = ParserInput::new(raw);
    let mut parser = Parser::new(&mut input);
    let mut items = Vec::new();
    loop {
        parser.skip_whitespace();
        if parser.is_exhausted() {
            break;
        }
        let start = parser.position();
        let mut comma_end = None;
        while let Ok(tok) = parser.next() {
            if matches!(tok, Token::Comma) {
                comma_end = Some(parser.position());
                break;
            }
        }
        let end = comma_end.unwrap_or_else(|| parser.position());
        let slice = parser.slice(start..end).trim_end_matches(',').trim();
        if !slice.is_empty() {
            items.push(slice);
        }
    }
    items
}

/// Maximum byte size of an expanded nested CSS selector to prevent exponential `& &` blowup.
const MAX_NESTED_SELECTOR_BYTES: usize = 16 * 1024;

fn push_selector_part(out: &mut String, part: &str) -> bool {
    if out.len().saturating_add(part.len()) > MAX_NESTED_SELECTOR_BYTES {
        return false;
    }
    out.push_str(part);
    true
}

fn substitute_nesting_selector(
    raw: &str,
    parent_ref: &str,
    depth: usize,
) -> Option<(String, bool)> {
    if depth >= MAX_NESTING_DEPTH || raw.len() > MAX_NESTED_SELECTOR_BYTES {
        return None;
    }
    let mut input = ParserInput::new(raw);
    let mut parser = Parser::new(&mut input);
    let mut out = String::with_capacity(raw.len().min(MAX_NESTED_SELECTOR_BYTES));
    let mut had_ampersand = false;
    let mut copied_until = parser.position();

    loop {
        let before = parser.position();
        let Ok(token) = parser.next_including_whitespace_and_comments().cloned() else {
            break;
        };
        match token {
            Token::Delim('&') => {
                if !push_selector_part(&mut out, parser.slice(copied_until..before))
                    || !push_selector_part(&mut out, parent_ref)
                {
                    return None;
                }
                copied_until = parser.position();
                had_ampersand = true;
            }
            Token::Function(_) => {
                let after_open = parser.position();
                let open_str = parser.slice(before..after_open).to_string();
                let inner_raw = parser
                    .parse_nested_block(|nested| {
                        let inner_start = nested.position();
                        while nested.next_including_whitespace_and_comments().is_ok() {}
                        Ok::<_, ParseError<'_, ()>>(nested.slice_from(inner_start).to_string())
                    })
                    .unwrap_or_default();
                let (sub, nested_had) =
                    substitute_nesting_selector(&inner_raw, parent_ref, depth + 1)?;
                if nested_had {
                    if !push_selector_part(&mut out, parser.slice(copied_until..before))
                        || !push_selector_part(&mut out, &open_str)
                        || !push_selector_part(&mut out, &sub)
                        || !push_selector_part(&mut out, ")")
                    {
                        return None;
                    }
                    copied_until = parser.position();
                    had_ampersand = true;
                }
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock => {
                let (open_ch, close_ch) = match token {
                    Token::ParenthesisBlock => ("(", ")"),
                    Token::SquareBracketBlock => ("[", "]"),
                    _ => unreachable!(),
                };
                let inner_raw = parser
                    .parse_nested_block(|nested| {
                        let inner_start = nested.position();
                        while nested.next_including_whitespace_and_comments().is_ok() {}
                        Ok::<_, ParseError<'_, ()>>(nested.slice_from(inner_start).to_string())
                    })
                    .unwrap_or_default();
                let (sub, nested_had) =
                    substitute_nesting_selector(&inner_raw, parent_ref, depth + 1)?;
                if nested_had {
                    if !push_selector_part(&mut out, parser.slice(copied_until..before))
                        || !push_selector_part(&mut out, open_ch)
                        || !push_selector_part(&mut out, &sub)
                        || !push_selector_part(&mut out, close_ch)
                    {
                        return None;
                    }
                    copied_until = parser.position();
                    had_ampersand = true;
                }
            }
            _ => {}
        }
    }
    if !push_selector_part(&mut out, parser.slice_from(copied_until)) {
        return None;
    }
    Some((out, had_ampersand))
}

fn resolve_nested_selector_list(
    raw_child_list: &str,
    parent_selectors: &[Selector],
    parent_raw: &str,
) -> Option<(Vec<Selector>, String)> {
    if raw_child_list.len() > MAX_NESTED_SELECTOR_BYTES {
        return None;
    }
    let parent_ref = build_parent_ref(parent_selectors, parent_raw);
    if parent_ref.len() > MAX_NESTED_SELECTOR_BYTES {
        return None;
    }
    let parts = split_top_level_selectors(raw_child_list);
    if parts.is_empty() {
        return None;
    }
    let mut resolved_parts = Vec::with_capacity(parts.len());
    let mut selectors = Vec::with_capacity(parts.len());
    let mut total_bytes = 0_usize;
    for part in parts {
        let (substituted, had_amp) = substitute_nesting_selector(part, &parent_ref, 0)?;
        let full = if had_amp {
            substituted
        } else {
            if parent_ref
                .len()
                .saturating_add(1)
                .saturating_add(part.len())
                > MAX_NESTED_SELECTOR_BYTES
            {
                return None;
            }
            format!("{parent_ref} {part}")
        };
        let sep = if resolved_parts.is_empty() { 0 } else { 2 };
        total_bytes = total_bytes.saturating_add(sep).saturating_add(full.len());
        if total_bytes > MAX_NESTED_SELECTOR_BYTES {
            return None;
        }
        let parsed = {
            let mut p_in = ParserInput::new(&full);
            let mut p = Parser::new(&mut p_in);
            let parsed = parse_selector_list(&mut p).ok()?;
            p.skip_whitespace();
            if !p.is_exhausted() {
                return None;
            }
            parsed
        };
        selectors.extend(parsed);
        resolved_parts.push(full);
    }
    Some((selectors, resolved_parts.join(", ")))
}

#[allow(clippy::too_many_arguments)]
fn parse_style_body(
    input: &mut Parser<'_, '_>,
    parent_selectors: &[Selector],
    parent_raw: &str,
    layer_prefix: Option<&str>,
    layers: &mut Vec<String>,
    next_anon_layer: &mut usize,
    depth: usize,
    out: &mut Vec<StyleRule>,
) {
    if depth >= MAX_NESTING_DEPTH {
        return;
    }
    let mut current_decls = Vec::new();
    let mut saw_nested = false;
    let mut body_parser = StyleBodyParser {
        parent_selectors,
        parent_raw,
        layer_prefix,
        layers,
        next_anon_layer,
        depth,
    };
    let iter = RuleBodyParser::new(input, &mut body_parser);
    for item in iter.flatten() {
        match item {
            StyleBodyItem::Empty => {}
            StyleBodyItem::Decl(decl) => current_decls.push(decl),
            StyleBodyItem::NestedRules(nested_rules) => {
                saw_nested = true;
                if !current_decls.is_empty() {
                    out.push(StyleRule {
                        selectors: parent_selectors.to_vec(),
                        declarations: std::mem::take(&mut current_decls),
                        layer: layer_prefix.map(ToString::to_string),
                        container_conditions: Vec::new(),
                    });
                }
                out.extend(nested_rules);
            }
        }
    }
    if !current_decls.is_empty() || !saw_nested {
        out.push(StyleRule {
            selectors: parent_selectors.to_vec(),
            declarations: current_decls,
            layer: layer_prefix.map(ToString::to_string),
            container_conditions: Vec::new(),
        });
    }
}

enum StyleBodyItem {
    Empty,
    Decl(Declaration),
    NestedRules(Vec<StyleRule>),
}

enum NestedAtPrelude {
    Media { matches_print: bool },
    Supports { matches: bool },
    Container(ContainerQueryClause),
    LayerStmt(Vec<String>),
    LayerSingle(String),
    LayerBlockAnon,
}

struct StyleBodyParser<'a> {
    parent_selectors: &'a [Selector],
    parent_raw: &'a str,
    layer_prefix: Option<&'a str>,
    layers: &'a mut Vec<String>,
    next_anon_layer: &'a mut usize,
    depth: usize,
}

impl<'i> DeclarationParser<'i> for StyleBodyParser<'_> {
    type Declaration = StyleBodyItem;
    type Error = ();

    fn parse_value<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
        declaration_start: &ParserState,
    ) -> Result<Self::Declaration, ParseError<'i, Self::Error>> {
        StyleDeclarationParser
            .parse_value(name, input, declaration_start)
            .map(StyleBodyItem::Decl)
    }
}

impl<'i> QualifiedRuleParser<'i> for StyleBodyParser<'_> {
    type Prelude = String;
    type QualifiedRule = StyleBodyItem;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        let start = input.position();
        while input.next_including_whitespace_and_comments().is_ok() {}
        let raw = input.slice_from(start).trim().to_string();
        if raw.is_empty() {
            return Err(input.new_custom_error(()));
        }
        Ok(raw)
    }

    fn parse_block<'t>(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::QualifiedRule, ParseError<'i, Self::Error>> {
        let Some((child_selectors, child_raw)) =
            resolve_nested_selector_list(&prelude, self.parent_selectors, self.parent_raw)
        else {
            return Ok(StyleBodyItem::Empty);
        };
        let mut nested_rules = Vec::new();
        parse_style_body(
            input,
            &child_selectors,
            &child_raw,
            self.layer_prefix,
            self.layers,
            self.next_anon_layer,
            self.depth + 1,
            &mut nested_rules,
        );
        Ok(StyleBodyItem::NestedRules(nested_rules))
    }
}

impl<'i> AtRuleParser<'i> for StyleBodyParser<'_> {
    type Prelude = NestedAtPrelude;
    type AtRule = StyleBodyItem;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        if name.eq_ignore_ascii_case("media") {
            let matches_print = parse_media_matches_print(input);
            Ok(NestedAtPrelude::Media { matches_print })
        } else if name.eq_ignore_ascii_case("supports") {
            let matches = parse_supports_condition(input, self.depth);
            while input.next().is_ok() {}
            Ok(NestedAtPrelude::Supports { matches })
        } else if name.eq_ignore_ascii_case("container") {
            let clause = parse_container_prelude(input).map_err(|_| input.new_custom_error(()))?;
            Ok(NestedAtPrelude::Container(clause))
        } else if name.eq_ignore_ascii_case("layer") {
            match parse_layer_prelude(input).map_err(|()| input.new_custom_error(()))? {
                AtRulePrelude::LayerStmt(names) => Ok(NestedAtPrelude::LayerStmt(names)),
                AtRulePrelude::LayerSingle(n) => Ok(NestedAtPrelude::LayerSingle(n)),
                AtRulePrelude::LayerBlockAnon => Ok(NestedAtPrelude::LayerBlockAnon),
                _ => Err(input.new_custom_error(())),
            }
        } else {
            Err(input.new_error(BasicParseErrorKind::AtRuleInvalid(name)))
        }
    }

    fn rule_without_block(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
    ) -> Result<Self::AtRule, ()> {
        match prelude {
            NestedAtPrelude::LayerStmt(names) => {
                for n in names {
                    let _ = register_layer(self.layers, self.layer_prefix, &n);
                }
                Ok(StyleBodyItem::Empty)
            }
            NestedAtPrelude::LayerSingle(n) => {
                let _ = register_layer(self.layers, self.layer_prefix, &n);
                Ok(StyleBodyItem::Empty)
            }
            _ => Err(()),
        }
    }

    fn parse_block<'t>(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::AtRule, ParseError<'i, Self::Error>> {
        let mut container_clause: Option<ContainerQueryClause> = None;
        let (active, next_layer) = match prelude {
            NestedAtPrelude::Media { matches_print } => {
                (matches_print, self.layer_prefix.map(ToString::to_string))
            }
            NestedAtPrelude::Supports { matches } => {
                (matches, self.layer_prefix.map(ToString::to_string))
            }
            NestedAtPrelude::Container(clause) => {
                container_clause = Some(clause);
                (true, self.layer_prefix.map(ToString::to_string))
            }
            NestedAtPrelude::LayerSingle(n) => (
                true,
                Some(register_layer(self.layers, self.layer_prefix, &n)),
            ),
            NestedAtPrelude::LayerBlockAnon => (
                true,
                Some(alloc_anon_layer(
                    self.layers,
                    self.next_anon_layer,
                    self.layer_prefix,
                )),
            ),
            NestedAtPrelude::LayerStmt(_) => return Err(input.new_custom_error(())),
        };
        let mut nested_rules = Vec::new();
        if active {
            parse_style_body(
                input,
                self.parent_selectors,
                self.parent_raw,
                next_layer.as_deref(),
                self.layers,
                self.next_anon_layer,
                self.depth + 1,
                &mut nested_rules,
            );
            if let Some(clause) = container_clause {
                for rule in &mut nested_rules {
                    rule.container_conditions.insert(0, clause.clone());
                }
            }
        }
        Ok(StyleBodyItem::NestedRules(nested_rules))
    }
}

impl RuleBodyItemParser<'_, StyleBodyItem, ()> for StyleBodyParser<'_> {
    fn parse_declarations(&self) -> bool {
        true
    }

    fn parse_qualified(&self) -> bool {
        true
    }
}

fn parse_page_prelude(input: &mut Parser<'_, '_>) -> Result<Vec<PageSelector>, ()> {
    input.skip_whitespace();
    if input.is_exhausted() {
        return Ok(vec![PageSelector::default()]);
    }
    let mut selectors = Vec::new();
    loop {
        input.skip_whitespace();
        let name = input
            .try_parse(|p| p.expect_ident().map(ToString::to_string))
            .ok();
        let mut pseudos = Vec::new();
        while input.try_parse(Parser::expect_colon).is_ok() {
            let ident = input.expect_ident().map_err(|_| ())?;
            let pseudo = if ident.eq_ignore_ascii_case("first") {
                PagePseudo::First
            } else if ident.eq_ignore_ascii_case("left") {
                PagePseudo::Left
            } else if ident.eq_ignore_ascii_case("right") {
                PagePseudo::Right
            } else if ident.eq_ignore_ascii_case("blank") {
                PagePseudo::Blank
            } else {
                return Err(());
            };
            pseudos.push(pseudo);
        }
        if name.is_none() && pseudos.is_empty() {
            return Err(());
        }
        selectors.push(PageSelector { name, pseudos });
        input.skip_whitespace();
        if input.is_exhausted() {
            break;
        }
        input.expect_comma().map_err(|_| ())?;
    }
    Ok(selectors)
}

/// Evaluates an HTML `media="..."` attribute or CSS `@media` query string against Pagedom's
/// `print` output medium.
///
/// An empty or whitespace-only media list matches `print` (equivalent to `all`).
#[must_use]
pub fn media_query_matches_print(media: &str) -> bool {
    let trimmed = media.trim();
    if trimmed.is_empty() {
        return true;
    }
    let mut input = ParserInput::new(trimmed);
    let mut parser = Parser::new(&mut input);
    parse_media_matches_print(&mut parser)
}

/// Extracts active CSS `@import "..." [media];` / `@import url("...") [media];` URLs from a
/// stylesheet whose optional media query matches `print`, in source order.
///
/// Per CSS Cascading & Inheritance, `@import` rules are recognized at the start of a stylesheet
/// (preceded only by `@charset` or `@layer` statements).
#[must_use]
pub fn extract_import_urls(css: &str) -> Vec<String> {
    let mut input = ParserInput::new(css);
    let mut parser = Parser::new(&mut input);
    let mut urls = Vec::new();
    let mut rule_parser = ImportScanParser;
    for item in StyleSheetParser::new(&mut parser, &mut rule_parser) {
        match item {
            Ok(Some(url)) => urls.push(url),
            Ok(None) => {}
            Err(_) => break,
        }
    }
    urls
}

struct ImportScanParser;

impl<'i> QualifiedRuleParser<'i> for ImportScanParser {
    type Prelude = ();
    type QualifiedRule = Option<String>;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        // First non-@import qualified rule ends the leading @import section per CSS spec.
        Err(input.new_custom_error(()))
    }
}

impl<'i> AtRuleParser<'i> for ImportScanParser {
    type Prelude = Option<String>;
    type AtRule = Option<String>;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        if name.eq_ignore_ascii_case("charset") {
            while input.next().is_ok() {}
            return Ok(None);
        }
        if name.eq_ignore_ascii_case("layer") {
            // Only statement `@layer a, b;` (without block) may precede `@import`.
            while input.next().is_ok() {}
            return Ok(None);
        }
        if !name.eq_ignore_ascii_case("import") {
            return Err(input.new_custom_error(()));
        }
        input.skip_whitespace();
        let url = match input.next() {
            Ok(Token::QuotedString(s) | Token::UnquotedUrl(s)) => s.to_string(),
            Ok(Token::Function(fn_name)) if fn_name.eq_ignore_ascii_case("url") => input
                .parse_nested_block(|nested| {
                    nested.skip_whitespace();
                    let s = nested
                        .expect_string_cloned()
                        .map_err(|_| nested.new_custom_error(()))?;
                    nested.skip_whitespace();
                    Ok(s.to_string())
                })?,
            _ => return Ok(None),
        };
        skip_import_layer_and_supports(input);
        let matches = parse_media_matches_print(input);
        if matches && !url.trim().is_empty() {
            Ok(Some(url))
        } else {
            Ok(None)
        }
    }

    fn rule_without_block(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
    ) -> Result<Self::AtRule, ()> {
        Ok(prelude)
    }
}

/// Skips optional `layer`, `layer(<name>)`, and `supports(<cond>)` clauses in `@import` preludes
/// so they are not misinterpreted as unknown media types.
fn skip_import_layer_and_supports(input: &mut Parser<'_, '_>) {
    input.skip_whitespace();
    if input
        .try_parse(|p| {
            p.expect_ident_matching("layer")
                .map_err(|_| p.new_custom_error::<_, ()>(()))
        })
        .is_err()
    {
        let _ = input.try_parse(|p| {
            p.expect_function_matching("layer")
                .map_err(|_| p.new_custom_error::<_, ()>(()))?;
            p.parse_nested_block(|nested| {
                while nested.next().is_ok() {}
                Ok::<(), ParseError<'_, ()>>(())
            })
        });
    }
    input.skip_whitespace();
    let _ = input.try_parse(|p| {
        p.expect_function_matching("supports")
            .map_err(|_| p.new_custom_error::<_, ()>(()))?;
        p.parse_nested_block(|nested| {
            while nested.next().is_ok() {}
            Ok::<(), ParseError<'_, ()>>(())
        })
    });
}

fn parse_media_matches_print(input: &mut Parser<'_, '_>) -> bool {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum MediaType {
        Print,
        All,
        Other,
    }

    let mut saw_any_item = false;
    let mut matched_any_item = false;

    loop {
        input.skip_whitespace();
        if input.is_exhausted() {
            break;
        }

        let mut negated = false;
        let mut media_type: Option<MediaType> = None;
        let mut saw_token_in_item = false;
        let mut expect_media_type = true;

        loop {
            let Ok(token) = input.next().cloned() else {
                break;
            };
            match token {
                Token::Comma => {
                    break;
                }
                Token::Ident(ident) => {
                    saw_token_in_item = true;
                    if expect_media_type {
                        if ident.eq_ignore_ascii_case("not") {
                            negated = true;
                        } else if ident.eq_ignore_ascii_case("only") {
                            negated = false;
                        } else {
                            media_type = Some(if ident.eq_ignore_ascii_case("print") {
                                MediaType::Print
                            } else if ident.eq_ignore_ascii_case("all") {
                                MediaType::All
                            } else {
                                MediaType::Other
                            });
                            expect_media_type = false;
                        }
                    }
                }
                Token::ParenthesisBlock => {
                    saw_token_in_item = true;
                    expect_media_type = false;
                    let _ = input.parse_nested_block(|nested| {
                        while nested.next().is_ok() {}
                        Ok::<(), ParseError<'_, ()>>(())
                    });
                }
                Token::Function(_) | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                    saw_token_in_item = true;
                    expect_media_type = false;
                    let _ = input.parse_nested_block(|nested| {
                        while nested.next().is_ok() {}
                        Ok::<(), ParseError<'_, ()>>(())
                    });
                }
                _ => {
                    saw_token_in_item = true;
                    expect_media_type = false;
                }
            }
        }

        if saw_token_in_item {
            saw_any_item = true;
            let item_matches = match media_type {
                None => true,
                Some(MediaType::Print | MediaType::All) => !negated,
                Some(MediaType::Other) => negated,
            };
            if item_matches {
                matched_any_item = true;
            }
        }
    }

    !saw_any_item || matched_any_item
}

enum PageDescriptor {
    Geometry(PageGeometryDecl),
    StyleDecl(Declaration),
    MarginBox(MarginBoxRule),
    FootnoteArea(Vec<Declaration>),
    IgnoredMarginBox,
}

enum PageNestedAtRule {
    MarginBox(MarginBoxKind),
    Footnote,
    Ignored,
}

fn is_page_geometry_descriptor(name: &str) -> bool {
    name.eq_ignore_ascii_case("size")
        || name.eq_ignore_ascii_case("margin")
        || name.eq_ignore_ascii_case("margin-top")
        || name.eq_ignore_ascii_case("margin-right")
        || name.eq_ignore_ascii_case("margin-bottom")
        || name.eq_ignore_ascii_case("margin-left")
        || name.eq_ignore_ascii_case("bleed")
        || name.eq_ignore_ascii_case("marks")
}

struct PageBodyParser;

impl<'i> DeclarationParser<'i> for PageBodyParser {
    type Declaration = PageDescriptor;
    type Error = ();

    fn parse_value<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
        _declaration_start: &ParserState,
    ) -> Result<Self::Declaration, ParseError<'i, Self::Error>> {
        let (raw_slice, important) = slice_raw_value_with_important(input);
        if name.starts_with("--") {
            return Ok(PageDescriptor::StyleDecl(Declaration {
                property: Property::Custom {
                    name: name.to_string(),
                    value: raw_slice.to_string(),
                },
                important,
            }));
        }
        if slice_might_contain_var(raw_slice) {
            let mut vi = ParserInput::new(raw_slice);
            let mut vp = Parser::new(&mut vi);
            if parser_contains_var(&mut vp) {
                let lower = name.to_ascii_lowercase();
                if is_page_geometry_descriptor(&lower) {
                    return Ok(PageDescriptor::Geometry(PageGeometryDecl {
                        value: PageGeometryValue::DeferredVar {
                            name: lower,
                            raw_value: raw_slice.to_string(),
                        },
                        important,
                    }));
                }
                return Ok(PageDescriptor::StyleDecl(Declaration {
                    property: Property::DeferredVar {
                        name: lower,
                        raw_value: raw_slice.to_string(),
                    },
                    important,
                }));
            }
        }

        let mut vi = ParserInput::new(raw_slice);
        let mut vp = Parser::new(&mut vi);
        let value = if name.eq_ignore_ascii_case("size") {
            PageGeometryValue::Size(
                parse_page_size(&mut vp).map_err(|_| input.new_custom_error(()))?,
            )
        } else if name.eq_ignore_ascii_case("margin") {
            PageGeometryValue::Margin(
                parse_box_shorthand(&mut vp, false).map_err(|_| input.new_custom_error(()))?,
            )
        } else if name.eq_ignore_ascii_case("margin-top") {
            PageGeometryValue::MarginTop(
                parse_length(&mut vp).map_err(|_| input.new_custom_error(()))?,
            )
        } else if name.eq_ignore_ascii_case("margin-right") {
            PageGeometryValue::MarginRight(
                parse_length(&mut vp).map_err(|_| input.new_custom_error(()))?,
            )
        } else if name.eq_ignore_ascii_case("margin-bottom") {
            PageGeometryValue::MarginBottom(
                parse_length(&mut vp).map_err(|_| input.new_custom_error(()))?,
            )
        } else if name.eq_ignore_ascii_case("margin-left") {
            PageGeometryValue::MarginLeft(
                parse_length(&mut vp).map_err(|_| input.new_custom_error(()))?,
            )
        } else if name.eq_ignore_ascii_case("bleed") {
            PageGeometryValue::Bleed(
                parse_page_bleed(&mut vp).map_err(|_| input.new_custom_error(()))?,
            )
        } else if name.eq_ignore_ascii_case("marks") {
            PageGeometryValue::Marks(
                parse_page_marks(&mut vp).map_err(|_| input.new_custom_error(()))?,
            )
        } else {
            let property =
                parse_property(&name, &mut vp).map_err(|_| input.new_custom_error(()))?;
            vp.skip_whitespace();
            if !vp.is_exhausted() {
                return Err(input.new_custom_error(()));
            }
            return Ok(PageDescriptor::StyleDecl(Declaration {
                property,
                important,
            }));
        };
        vp.skip_whitespace();
        if !vp.is_exhausted() {
            return Err(input.new_custom_error(()));
        }
        Ok(PageDescriptor::Geometry(PageGeometryDecl {
            value,
            important,
        }))
    }
}

impl<'i> AtRuleParser<'i> for PageBodyParser {
    type Prelude = PageNestedAtRule;
    type AtRule = PageDescriptor;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        input.skip_whitespace();
        if name.eq_ignore_ascii_case("footnote") {
            Ok(PageNestedAtRule::Footnote)
        } else if let Some(kind) = MarginBoxKind::from_name(&name) {
            Ok(PageNestedAtRule::MarginBox(kind))
        } else {
            Ok(PageNestedAtRule::Ignored)
        }
    }

    fn parse_block<'t>(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::AtRule, ParseError<'i, Self::Error>> {
        match prelude {
            PageNestedAtRule::MarginBox(kind) => {
                let declarations = parse_declaration_block(input);
                Ok(PageDescriptor::MarginBox(MarginBoxRule {
                    kind,
                    declarations,
                }))
            }
            PageNestedAtRule::Footnote => {
                let declarations = parse_declaration_block(input);
                Ok(PageDescriptor::FootnoteArea(declarations))
            }
            PageNestedAtRule::Ignored => Ok(PageDescriptor::IgnoredMarginBox),
        }
    }
}

impl QualifiedRuleParser<'_> for PageBodyParser {
    type Prelude = ();
    type QualifiedRule = PageDescriptor;
    type Error = ();
}

impl RuleBodyItemParser<'_, PageDescriptor, ()> for PageBodyParser {
    fn parse_declarations(&self) -> bool {
        true
    }

    fn parse_qualified(&self) -> bool {
        false
    }
}

fn parse_declaration_block(input: &mut Parser<'_, '_>) -> Vec<Declaration> {
    let mut decl_parser = StyleDeclarationParser;
    let mut decls = Vec::new();
    let iter = RuleBodyParser::new(input, &mut decl_parser);
    for decl in iter.flatten() {
        decls.push(decl);
    }
    decls
}

struct StyleDeclarationParser;

impl<'i> DeclarationParser<'i> for StyleDeclarationParser {
    type Declaration = Declaration;
    type Error = ();

    fn parse_value<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
        _declaration_start: &ParserState,
    ) -> Result<Self::Declaration, ParseError<'i, Self::Error>> {
        let (raw_slice, important) = slice_raw_value_with_important(input);
        if name.starts_with("--") {
            return Ok(Declaration {
                property: Property::Custom {
                    name: name.to_string(),
                    value: raw_slice.to_string(),
                },
                important,
            });
        }
        if slice_might_contain_var(raw_slice) {
            let mut vi = ParserInput::new(raw_slice);
            let mut vp = Parser::new(&mut vi);
            if parser_contains_var(&mut vp) {
                return Ok(Declaration {
                    property: Property::DeferredVar {
                        name: name.to_ascii_lowercase(),
                        raw_value: raw_slice.to_string(),
                    },
                    important,
                });
            }
        }
        let mut vi = ParserInput::new(raw_slice);
        let mut vp = Parser::new(&mut vi);
        let property = parse_property(&name, &mut vp).map_err(|_| input.new_custom_error(()))?;
        vp.skip_whitespace();
        if !vp.is_exhausted() {
            return Err(input.new_custom_error(()));
        }
        Ok(Declaration {
            property,
            important,
        })
    }
}

impl AtRuleParser<'_> for StyleDeclarationParser {
    type Prelude = ();
    type AtRule = Declaration;
    type Error = ();
}

impl QualifiedRuleParser<'_> for StyleDeclarationParser {
    type Prelude = ();
    type QualifiedRule = Declaration;
    type Error = ();
}

impl RuleBodyItemParser<'_, Declaration, ()> for StyleDeclarationParser {
    fn parse_declarations(&self) -> bool {
        true
    }

    fn parse_qualified(&self) -> bool {
        false
    }
}

enum FontFaceDescriptor {
    Family(String),
    Src(Vec<FontFaceSrc>),
    Weight((u16, u16)),
    Style(FontStyle),
}

struct FontFaceBodyParser;

impl<'i> DeclarationParser<'i> for FontFaceBodyParser {
    type Declaration = FontFaceDescriptor;
    type Error = ();

    fn parse_value<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
        _declaration_start: &ParserState,
    ) -> Result<Self::Declaration, ParseError<'i, Self::Error>> {
        if name.eq_ignore_ascii_case("font-family") {
            let families = parse_font_family(input).map_err(|_| input.new_custom_error(()))?;
            let first = families
                .into_iter()
                .next()
                .ok_or_else(|| input.new_custom_error(()))?;
            input.skip_whitespace();
            if !input.is_exhausted() {
                return Err(input.new_custom_error(()));
            }
            Ok(FontFaceDescriptor::Family(first))
        } else if name.eq_ignore_ascii_case("src") {
            let sources =
                parse_font_face_src_list(input).map_err(|_| input.new_custom_error(()))?;
            Ok(FontFaceDescriptor::Src(sources))
        } else if name.eq_ignore_ascii_case("font-weight") {
            if input.try_parse(|p| p.expect_ident_matching("auto")).is_ok() {
                return Ok(FontFaceDescriptor::Weight((400, 400)));
            }
            let first = parse_font_weight(input).map_err(|_| input.new_custom_error(()))?;
            let second = input.try_parse(parse_font_weight).unwrap_or(first);
            let lo = first.min(second);
            let hi = first.max(second);
            Ok(FontFaceDescriptor::Weight((lo, hi)))
        } else if name.eq_ignore_ascii_case("font-style") {
            if input.try_parse(|p| p.expect_ident_matching("auto")).is_ok() {
                return Ok(FontFaceDescriptor::Style(FontStyle::Normal));
            }
            let style = parse_font_style(input).map_err(|_| input.new_custom_error(()))?;
            // Consume optional oblique angle tokens (e.g. `oblique 14deg` or `oblique -10deg 20deg`).
            while input.next().is_ok() {}
            Ok(FontFaceDescriptor::Style(style))
        } else {
            Err(input.new_custom_error(()))
        }
    }
}

impl AtRuleParser<'_> for FontFaceBodyParser {
    type Prelude = ();
    type AtRule = FontFaceDescriptor;
    type Error = ();
}

impl QualifiedRuleParser<'_> for FontFaceBodyParser {
    type Prelude = ();
    type QualifiedRule = FontFaceDescriptor;
    type Error = ();
}

impl RuleBodyItemParser<'_, FontFaceDescriptor, ()> for FontFaceBodyParser {
    fn parse_declarations(&self) -> bool {
        true
    }

    fn parse_qualified(&self) -> bool {
        false
    }
}

fn parse_font_face_src_list(
    input: &mut Parser<'_, '_>,
) -> Result<Vec<FontFaceSrc>, crate::CssParseError> {
    let mut sources = Vec::new();
    loop {
        input.skip_whitespace();
        let token = input.next().map_err(|_| crate::CssParseError)?.clone();
        match token {
            Token::UnquotedUrl(url) => {
                let format = parse_optional_font_format_and_tech(input);
                sources.push(FontFaceSrc::Url {
                    url: url.to_string(),
                    format,
                });
            }
            Token::Function(ref fn_name) if fn_name.eq_ignore_ascii_case("url") => {
                let url = input
                    .parse_nested_block(|args| {
                        args.skip_whitespace();
                        let s = args.expect_string_cloned()?;
                        args.skip_whitespace();
                        if !args.is_exhausted() {
                            return Err(args.new_custom_error(()));
                        }
                        Ok(s.to_string())
                    })
                    .map_err(|_: ParseError<'_, ()>| crate::CssParseError)?;
                let format = parse_optional_font_format_and_tech(input);
                sources.push(FontFaceSrc::Url { url, format });
            }
            Token::Function(ref fn_name) if fn_name.eq_ignore_ascii_case("local") => {
                let local_name = input
                    .parse_nested_block(|args| {
                        args.skip_whitespace();
                        let state = args.state();
                        if let Ok(s) = args.expect_string_cloned() {
                            args.skip_whitespace();
                            if !args.is_exhausted() {
                                return Err(args.new_custom_error(()));
                            }
                            return Ok(s.to_string());
                        }
                        args.reset(&state);
                        let first = args.expect_ident_cloned()?.to_string();
                        let mut full = first;
                        while let Ok(part) =
                            args.try_parse(|p| p.expect_ident().map(ToString::to_string))
                        {
                            full.push(' ');
                            full.push_str(&part);
                        }
                        args.skip_whitespace();
                        if !args.is_exhausted() {
                            return Err(args.new_custom_error(()));
                        }
                        Ok(full)
                    })
                    .map_err(|_: ParseError<'_, ()>| crate::CssParseError)?;
                sources.push(FontFaceSrc::Local(local_name));
            }
            _ => return Err(crate::CssParseError),
        }

        if input.try_parse(Parser::expect_comma).is_err() {
            break;
        }
    }

    if sources.is_empty() {
        return Err(crate::CssParseError);
    }
    Ok(sources)
}

fn parse_optional_font_format_and_tech(input: &mut Parser<'_, '_>) -> Option<String> {
    let mut format = None;
    loop {
        if format.is_none()
            && let Ok(fmt) = input.try_parse(|p| -> Result<String, ParseError<'_, ()>> {
                p.expect_function_matching("format")?;
                p.parse_nested_block(|args| {
                    args.skip_whitespace();
                    let state = args.state();
                    if let Ok(s) = args.expect_string_cloned() {
                        Ok(s.to_string())
                    } else {
                        args.reset(&state);
                        Ok(args.expect_ident_cloned()?.to_string())
                    }
                })
            })
        {
            format = Some(fmt);
            continue;
        }
        // Gracefully skip CSS Fonts 4 `tech(...)` hints if present.
        if input
            .try_parse(|p| {
                p.expect_function_matching("tech")?;
                p.parse_nested_block(|args| {
                    while args.next().is_ok() {}
                    Ok::<_, ParseError<'_, ()>>(())
                })
            })
            .is_ok()
        {
            continue;
        }
        break;
    }
    format
}

/// Parses a single property declaration value from a raw CSS value string (used after `var()` expansion).
#[must_use]
pub(crate) fn parse_property_from_str(name: &str, raw_value: &str) -> Option<Property> {
    let mut input = ParserInput::new(raw_value);
    let mut parser = Parser::new(&mut input);
    let prop = parse_property(name, &mut parser).ok()?;
    parser.skip_whitespace();
    if !parser.is_exhausted() {
        return None;
    }
    Some(prop)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn parse_property(
    name: &str,
    input: &mut Parser<'_, '_>,
) -> Result<Property, crate::CssParseError> {
    let mut stack_buf = [0_u8; 64];
    let lower: &str = if name.bytes().all(|b| !b.is_ascii_uppercase()) {
        name
    } else if name.len() <= stack_buf.len() && name.is_ascii() {
        for (dst, &src) in stack_buf.iter_mut().zip(name.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        std::str::from_utf8(&stack_buf[..name.len()]).map_err(|_| crate::CssParseError)?
    } else {
        return Err(crate::CssParseError);
    };
    match lower {
        "display" => parse_display(input).map(Property::Display),
        "box-sizing" => parse_box_sizing(input).map(Property::BoxSizing),
        "width" | "inline-size" => parse_size_length(input).map(Property::Width),
        "height" | "block-size" => parse_size_length(input).map(Property::Height),
        "min-width" | "min-inline-size" => parse_size_length(input).map(Property::MinWidth),
        "max-width" | "max-inline-size" => parse_size_length_or_none(input).map(Property::MaxWidth),
        "min-height" | "min-block-size" => parse_size_length(input).map(Property::MinHeight),
        "max-height" | "max-block-size" => {
            parse_size_length_or_none(input).map(Property::MaxHeight)
        }
        "aspect-ratio" => parse_aspect_ratio(input).map(Property::AspectRatio),
        "color" => parse_color(input).map(Property::Color),
        "background" => {
            parse_background_shorthand(input).map(|v| Property::Background(Box::new(v)))
        }
        "background-color" => parse_color(input).map(Property::BackgroundColor),
        "background-image" => parse_background_image_list(input).map(Property::BackgroundImage),
        "background-size" => parse_background_size(input).map(Property::BackgroundSize),
        "background-position" => parse_position_2d(input).map(Property::BackgroundPosition),
        "background-repeat" => parse_background_repeat(input).map(Property::BackgroundRepeat),
        "background-clip" => parse_background_clip(input).map(Property::BackgroundClip),
        "background-origin" => parse_background_origin(input).map(Property::BackgroundOrigin),
        "color-scheme" => parse_color_scheme(input).map(Property::ColorScheme),
        "translate" => crate::visual::parse_translate(input).map(Property::Translate),
        "scale" => crate::visual::parse_scale(input).map(Property::Scale),
        "rotate" => crate::visual::parse_rotate(input).map(Property::Rotate),
        "filter" => crate::modern::parse_filter(input).map(Property::Filter),
        "place-items" => parse_place_items(input).map(|(a, j)| Property::PlaceItems(a, j)),
        "place-content" => parse_place_content(input).map(|(a, j)| Property::PlaceContent(a, j)),
        "place-self" => parse_place_self(input).map(|(a, j)| Property::PlaceSelf(a, j)),
        "text-wrap" => parse_text_wrap(input).map(|(m, s)| Property::TextWrap(m, s)),
        "text-wrap-mode" => parse_text_wrap_mode(input).map(Property::TextWrapMode),
        "text-wrap-style" => parse_text_wrap_style(input).map(Property::TextWrapStyle),
        "box-shadow" => parse_box_shadow(input).map(Property::BoxShadow),
        "opacity" => parse_opacity(input).map(Property::Opacity),
        "visibility" => parse_visibility(input).map(Property::Visibility),
        "overflow" => parse_overflow(input).map(|(x, y)| Property::Overflow(x, y)),
        "overflow-x" => parse_overflow_single(input).map(Property::OverflowX),
        "overflow-y" => parse_overflow_single(input).map(Property::OverflowY),
        "transform" => parse_transform(input).map(Property::Transform),
        "transform-origin" => parse_transform_origin(input).map(Property::TransformOrigin),
        "font-family" => parse_font_family(input).map(|v| Property::FontFamily(Arc::from(v))),
        "font-size" => parse_font_size(input).map(Property::FontSize),
        "font-weight" => parse_font_weight(input).map(Property::FontWeight),
        "font-style" => parse_font_style(input).map(Property::FontStyle),
        "line-height" => parse_line_height(input).map(Property::LineHeight),
        "letter-spacing" => parse_letter_spacing(input).map(Property::LetterSpacing),
        "direction" => parse_direction(input).map(Property::Direction),
        "unicode-bidi" => parse_unicode_bidi(input).map(Property::UnicodeBidi),
        "text-align" => parse_text_align(input).map(Property::TextAlign),
        "text-align-last" => parse_text_align_last(input).map(Property::TextAlignLast),
        "text-underline-offset" => {
            parse_text_underline_offset(input).map(Property::TextUnderlineOffset)
        }
        "tab-size" => parse_tab_size(input).map(Property::TabSize),
        "text-transform" => parse_text_transform(input).map(Property::TextTransform),
        "text-decoration" => parse_text_decoration_shorthand(input).map(Property::TextDecoration),
        "text-decoration-line" => {
            parse_text_decoration_line(input).map(Property::TextDecorationLine)
        }
        "text-decoration-style" => {
            parse_text_decoration_style(input).map(Property::TextDecorationStyle)
        }
        "text-decoration-color" => parse_color(input).map(Property::TextDecorationColor),
        "text-decoration-thickness" => {
            parse_text_decoration_thickness(input).map(Property::TextDecorationThickness)
        }
        "white-space" => parse_white_space(input).map(Property::WhiteSpace),
        "overflow-wrap" | "word-wrap" => parse_overflow_wrap(input).map(Property::OverflowWrap),
        "word-break" => parse_word_break(input).map(Property::WordBreak),
        "text-indent" => parse_length(input).map(Property::TextIndent),
        "list-style" => parse_list_style_shorthand(input).map(Property::ListStyle),
        "list-style-type" => parse_list_style_type(input).map(Property::ListStyleType),
        "list-style-position" => parse_list_style_position(input).map(Property::ListStylePosition),
        "list-style-image" => parse_list_style_image(input).map(Property::ListStyleImage),
        "vertical-align" => parse_vertical_align(input).map(Property::VerticalAlign),
        "margin" => parse_margin_box_shorthand(input).map(|v| Property::Margin(Box::new(v))),
        "margin-top" => parse_margin_length(input).map(Property::MarginTop),
        "margin-right" => parse_margin_length(input).map(Property::MarginRight),
        "margin-bottom" => parse_margin_length(input).map(Property::MarginBottom),
        "margin-left" => parse_margin_length(input).map(Property::MarginLeft),
        "margin-inline" => {
            parse_two_margin_lengths(input).map(|(s, e)| Property::MarginInline(s, e))
        }
        "margin-block" => parse_two_margin_lengths(input).map(|(s, e)| Property::MarginBlock(s, e)),
        "margin-inline-start" => parse_margin_length(input).map(Property::MarginInlineStart),
        "margin-inline-end" => parse_margin_length(input).map(Property::MarginInlineEnd),
        "margin-block-start" => parse_margin_length(input).map(Property::MarginBlockStart),
        "margin-block-end" => parse_margin_length(input).map(Property::MarginBlockEnd),
        "padding" => parse_box_shorthand(input, false).map(|v| Property::Padding(Box::new(v))),
        "padding-top" => parse_length(input).map(Property::PaddingTop),
        "padding-right" => parse_length(input).map(Property::PaddingRight),
        "padding-bottom" => parse_length(input).map(Property::PaddingBottom),
        "padding-left" => parse_length(input).map(Property::PaddingLeft),
        "padding-inline" => parse_two_lengths(input).map(|(s, e)| Property::PaddingInline(s, e)),
        "padding-block" => parse_two_lengths(input).map(|(s, e)| Property::PaddingBlock(s, e)),
        "padding-inline-start" => parse_length(input).map(Property::PaddingInlineStart),
        "padding-inline-end" => parse_length(input).map(Property::PaddingInlineEnd),
        "padding-block-start" => parse_length(input).map(Property::PaddingBlockStart),
        "padding-block-end" => parse_length(input).map(Property::PaddingBlockEnd),
        "border" => parse_border_shorthand(input).map(|v| Property::Border(Box::new(v))),
        "border-top" => parse_border_shorthand(input).map(|v| Property::BorderTop(Box::new(v))),
        "border-right" => parse_border_shorthand(input).map(|v| Property::BorderRight(Box::new(v))),
        "border-bottom" => {
            parse_border_shorthand(input).map(|v| Property::BorderBottom(Box::new(v)))
        }
        "border-left" => parse_border_shorthand(input).map(|v| Property::BorderLeft(Box::new(v))),
        "border-inline" => {
            parse_border_shorthand(input).map(|v| Property::BorderInline(Box::new(v)))
        }
        "border-block" => parse_border_shorthand(input).map(|v| Property::BorderBlock(Box::new(v))),
        "border-inline-start" => {
            parse_border_shorthand(input).map(|v| Property::BorderInlineStart(Box::new(v)))
        }
        "border-inline-end" => {
            parse_border_shorthand(input).map(|v| Property::BorderInlineEnd(Box::new(v)))
        }
        "border-block-start" => {
            parse_border_shorthand(input).map(|v| Property::BorderBlockStart(Box::new(v)))
        }
        "border-block-end" => {
            parse_border_shorthand(input).map(|v| Property::BorderBlockEnd(Box::new(v)))
        }
        "border-inline-width" => parse_border_width(input).map(Property::BorderInlineWidth),
        "border-block-width" => parse_border_width(input).map(Property::BorderBlockWidth),
        "border-inline-start-width" => {
            parse_border_width(input).map(Property::BorderInlineStartWidth)
        }
        "border-inline-end-width" => parse_border_width(input).map(Property::BorderInlineEndWidth),
        "border-block-start-width" => {
            parse_border_width(input).map(Property::BorderBlockStartWidth)
        }
        "border-block-end-width" => parse_border_width(input).map(Property::BorderBlockEndWidth),
        "border-inline-style" => parse_border_style(input).map(Property::BorderInlineStyle),
        "border-block-style" => parse_border_style(input).map(Property::BorderBlockStyle),
        "border-inline-start-style" => {
            parse_border_style(input).map(Property::BorderInlineStartStyle)
        }
        "border-inline-end-style" => parse_border_style(input).map(Property::BorderInlineEndStyle),
        "border-block-start-style" => {
            parse_border_style(input).map(Property::BorderBlockStartStyle)
        }
        "border-block-end-style" => parse_border_style(input).map(Property::BorderBlockEndStyle),
        "border-inline-color" => parse_color(input).map(Property::BorderInlineColor),
        "border-block-color" => parse_color(input).map(Property::BorderBlockColor),
        "border-inline-start-color" => parse_color(input).map(Property::BorderInlineStartColor),
        "border-inline-end-color" => parse_color(input).map(Property::BorderInlineEndColor),
        "border-block-start-color" => parse_color(input).map(Property::BorderBlockStartColor),
        "border-block-end-color" => parse_color(input).map(Property::BorderBlockEndColor),
        "border-start-start-radius" => parse_length(input).map(Property::BorderStartStartRadius),
        "border-start-end-radius" => parse_length(input).map(Property::BorderStartEndRadius),
        "border-end-start-radius" => parse_length(input).map(Property::BorderEndStartRadius),
        "border-end-end-radius" => parse_length(input).map(Property::BorderEndEndRadius),
        "border-width" => {
            parse_box_shorthand(input, false).map(|v| Property::BorderWidth(Box::new(v)))
        }
        "border-top-width" => parse_border_width(input).map(Property::BorderTopWidth),
        "border-right-width" => parse_border_width(input).map(Property::BorderRightWidth),
        "border-bottom-width" => parse_border_width(input).map(Property::BorderBottomWidth),
        "border-left-width" => parse_border_width(input).map(Property::BorderLeftWidth),
        "border-style" => parse_border_style(input).map(Property::BorderStyle),
        "border-top-style" => parse_border_style(input).map(Property::BorderTopStyle),
        "border-right-style" => parse_border_style(input).map(Property::BorderRightStyle),
        "border-bottom-style" => parse_border_style(input).map(Property::BorderBottomStyle),
        "border-left-style" => parse_border_style(input).map(Property::BorderLeftStyle),
        "border-color" => parse_color(input).map(Property::BorderColor),
        "border-top-color" => parse_color(input).map(Property::BorderTopColor),
        "border-right-color" => parse_color(input).map(Property::BorderRightColor),
        "border-bottom-color" => parse_color(input).map(Property::BorderBottomColor),
        "border-left-color" => parse_color(input).map(Property::BorderLeftColor),
        "border-radius" => parse_border_radius(input).map(|v| Property::BorderRadius(Box::new(v))),
        "border-top-left-radius" => parse_length(input).map(Property::BorderTopLeftRadius),
        "border-top-right-radius" => parse_length(input).map(Property::BorderTopRightRadius),
        "border-bottom-right-radius" => parse_length(input).map(Property::BorderBottomRightRadius),
        "border-bottom-left-radius" => parse_length(input).map(Property::BorderBottomLeftRadius),
        "border-collapse" => parse_border_collapse(input).map(Property::BorderCollapse),
        "border-spacing" => parse_border_spacing(input).map(|(h, v)| Property::BorderSpacing(h, v)),
        "table-layout" => parse_table_layout(input).map(Property::TableLayout),
        "caption-side" => parse_caption_side(input).map(Property::CaptionSide),
        "flex-direction" => parse_flex_direction(input).map(Property::FlexDirection),
        "flex-wrap" => parse_flex_wrap(input).map(Property::FlexWrap),
        "flex-flow" => parse_flex_flow(input).map(|(d, w)| Property::FlexFlow(d, w)),
        "flex-grow" => parse_non_negative_f32(input).map(Property::FlexGrow),
        "flex-shrink" => parse_non_negative_f32(input).map(Property::FlexShrink),
        "flex-basis" => parse_size_length(input).map(Property::FlexBasis),
        "flex" => parse_flex_shorthand(input).map(Property::Flex),
        "justify-content" => parse_justify_content(input).map(Property::JustifyContent),
        "align-items" => parse_align_items(input).map(Property::AlignItems),
        "align-self" => parse_align_self(input).map(Property::AlignSelf),
        "align-content" => parse_align_content(input).map(Property::AlignContent),
        "justify-items" => parse_justify_items(input).map(Property::JustifyItems),
        "justify-self" => parse_justify_self(input).map(Property::JustifySelf),
        "gap" | "grid-gap" => parse_gap(input).map(Property::Gap),
        "row-gap" | "grid-row-gap" => parse_gap_single(input).map(Property::RowGap),
        "column-gap" | "grid-column-gap" => parse_gap_single(input).map(Property::ColumnGap),
        "order" => parse_i32(input).map(Property::Order),
        "grid-template-columns" => {
            parse_grid_template_tracks(input).map(Property::GridTemplateColumns)
        }
        "grid-template-rows" => parse_grid_template_tracks(input).map(Property::GridTemplateRows),
        "grid-template-areas" => parse_grid_template_areas(input).map(Property::GridTemplateAreas),
        "grid-area" => parse_grid_area(input).map(Property::GridArea),
        "grid-auto-columns" => parse_grid_auto_tracks(input).map(Property::GridAutoColumns),
        "grid-auto-rows" => parse_grid_auto_tracks(input).map(Property::GridAutoRows),
        "grid-auto-flow" => parse_grid_auto_flow(input).map(Property::GridAutoFlow),
        "grid-column" => parse_grid_line_shorthand(input).map(|(s, e)| Property::GridColumn(s, e)),
        "grid-column-start" => parse_grid_line_placement(input).map(Property::GridColumnStart),
        "grid-column-end" => parse_grid_line_placement(input).map(Property::GridColumnEnd),
        "grid-row" => parse_grid_line_shorthand(input).map(|(s, e)| Property::GridRow(s, e)),
        "grid-row-start" => parse_grid_line_placement(input).map(Property::GridRowStart),
        "grid-row-end" => parse_grid_line_placement(input).map(Property::GridRowEnd),
        "object-fit" => parse_object_fit(input).map(Property::ObjectFit),
        "object-position" => parse_position_2d(input).map(Property::ObjectPosition),
        "page" => parse_page_property(input).map(Property::Page),
        "position" => parse_position(input).map(Property::Position),
        "top" => parse_size_length(input).map(Property::Top),
        "right" => parse_size_length(input).map(Property::Right),
        "bottom" => parse_size_length(input).map(Property::Bottom),
        "left" => parse_size_length(input).map(Property::Left),
        "inset" => parse_margin_box_shorthand(input).map(|v| Property::Inset(Box::new(v))),
        "inset-inline" => parse_two_size_lengths(input).map(|(s, e)| Property::InsetInline(s, e)),
        "inset-inline-start" => parse_size_length(input).map(Property::InsetInlineStart),
        "inset-inline-end" => parse_size_length(input).map(Property::InsetInlineEnd),
        "inset-block" => parse_two_size_lengths(input).map(|(s, e)| Property::InsetBlock(s, e)),
        "inset-block-start" => parse_size_length(input).map(Property::InsetBlockStart),
        "inset-block-end" => parse_size_length(input).map(Property::InsetBlockEnd),
        "z-index" => parse_z_index(input).map(Property::ZIndex),
        "float" => parse_float_mode(input).map(Property::Float),
        "clear" => parse_clear_mode(input).map(Property::Clear),
        "string-set" => parse_string_set(input).map(Property::StringSet),
        "content" => parse_content_value(input).map(Property::Content),
        "bookmark-level" | "-weasy-bookmark-level" => {
            parse_bookmark_level(input).map(Property::BookmarkLevel)
        }
        "bookmark-label" | "-weasy-bookmark-label" => {
            parse_bookmark_label(input).map(Property::BookmarkLabel)
        }
        "bookmark-state" | "-weasy-bookmark-state" => {
            parse_bookmark_state(input).map(Property::BookmarkState)
        }
        "counter-reset" => parse_counter_ops(input, 0).map(Property::CounterReset),
        "counter-increment" => parse_counter_ops(input, 1).map(Property::CounterIncrement),
        "break-before" | "page-break-before" => parse_break_rule(input).map(Property::BreakBefore),
        "break-after" | "page-break-after" => parse_break_rule(input).map(Property::BreakAfter),
        "break-inside" | "page-break-inside" => parse_break_rule(input).map(Property::BreakInside),
        "orphans" => parse_positive_u16(input).map(Property::Orphans),
        "widows" => parse_positive_u16(input).map(Property::Widows),
        "column-count" => parse_column_count(input).map(Property::ColumnCount),
        "column-width" => parse_column_width(input).map(Property::ColumnWidth),
        "columns" => parse_columns_shorthand(input).map(Property::Columns),
        "column-rule" => parse_border_shorthand(input).map(|v| Property::ColumnRule(Box::new(v))),
        "column-rule-width" => parse_border_width(input).map(Property::ColumnRuleWidth),
        "column-rule-style" => parse_border_style(input).map(Property::ColumnRuleStyle),
        "column-rule-color" => parse_color(input).map(Property::ColumnRuleColor),
        "column-span" => parse_column_span(input).map(Property::ColumnSpan),
        "column-fill" => parse_column_fill(input).map(Property::ColumnFill),
        "hyphens" => parse_hyphens(input).map(Property::Hyphens),
        "font-feature-settings" => {
            parse_font_feature_settings(input).map(Property::FontFeatureSettings)
        }
        "font-variant-numeric" => {
            parse_font_variant_numeric(input).map(Property::FontVariantNumeric)
        }
        "font-variation-settings" => {
            parse_font_variation_settings(input).map(Property::FontVariationSettings)
        }
        "word-spacing" => parse_word_spacing(input).map(Property::WordSpacing),
        "box-decoration-break" => {
            parse_box_decoration_break(input).map(Property::BoxDecorationBreak)
        }
        "text-overflow" => parse_text_overflow(input).map(Property::TextOverflow),
        "text-shadow" => parse_text_shadow(input).map(Property::TextShadow),
        "mix-blend-mode" => parse_mix_blend_mode(input).map(Property::MixBlendMode),
        "outline" => parse_border_shorthand(input).map(|v| Property::Outline(Box::new(v))),
        "outline-width" => parse_border_width(input).map(Property::OutlineWidth),
        "outline-style" => parse_border_style(input).map(Property::OutlineStyle),
        "outline-color" => parse_color(input).map(Property::OutlineColor),
        "outline-offset" => parse_length(input).map(Property::OutlineOffset),
        "clip-path" => parse_clip_path(input).map(|v| Property::ClipPath(Box::new(v))),
        "container-type" => parse_container_type(input).map(Property::ContainerType),
        "container-name" => parse_container_name(input).map(Property::ContainerName),
        "container" => parse_container_shorthand(input).map(|(n, t)| Property::Container(n, t)),
        "fill" => parse_svg_paint(input).map(Property::SvgFill),
        "stroke" => parse_svg_paint(input).map(Property::SvgStroke),
        "stroke-width" => parse_svg_stroke_width(input).map(Property::SvgStrokeWidth),
        "fill-opacity" => parse_opacity(input).map(Property::SvgFillOpacity),
        "stroke-opacity" => parse_opacity(input).map(Property::SvgStrokeOpacity),
        "empty-cells" => parse_empty_cells(input).map(Property::EmptyCells),
        "line-clamp" | "-webkit-line-clamp" => parse_line_clamp(input).map(Property::LineClamp),
        _ => Err(crate::CssParseError),
    }
}

/// Returns `true` if `lower_name` is a CSS property supported by Pagedom (used for `@supports (prop: var(--x))`).
#[allow(clippy::too_many_lines)]
fn parse_color_scheme(input: &mut Parser<'_, '_>) -> Result<crate::ColorScheme, CssParseError> {
    let mut has_light = false;
    let mut has_dark = false;
    let mut first_pref: Option<crate::ColorScheme> = None;
    let mut is_normal = false;
    let mut saw_only = false;
    let mut count = 0_usize;

    while let Ok(tok) = input.next() {
        let Token::Ident(ident) = tok else {
            return Err(CssParseError);
        };
        count += 1;
        if ident.eq_ignore_ascii_case("normal") {
            if count > 1 || saw_only {
                return Err(CssParseError);
            }
            is_normal = true;
        } else if ident.eq_ignore_ascii_case("only") {
            if saw_only
                || (count > 1 && !has_light && !has_dark)
                || (has_light || has_dark) && !input.is_exhausted()
            {
                return Err(CssParseError);
            }
            saw_only = true;
        } else if ident.eq_ignore_ascii_case("light") {
            if saw_only && has_light {
                return Err(CssParseError);
            }
            has_light = true;
            if first_pref.is_none() {
                first_pref = Some(crate::ColorScheme::Light);
            }
        } else if ident.eq_ignore_ascii_case("dark") {
            if saw_only && has_dark {
                return Err(CssParseError);
            }
            has_dark = true;
            if first_pref.is_none() {
                first_pref = Some(crate::ColorScheme::Dark);
            }
        } else {
            return Err(CssParseError);
        }
    }

    if count == 0 {
        return Err(CssParseError);
    }
    if is_normal {
        return if count == 1 {
            Ok(crate::ColorScheme::Light)
        } else {
            Err(CssParseError)
        };
    }
    if !has_light && !has_dark {
        return Err(CssParseError);
    }
    if has_dark && !has_light {
        Ok(crate::ColorScheme::Dark)
    } else if has_light && !has_dark {
        Ok(crate::ColorScheme::Light)
    } else {
        Ok(first_pref.unwrap_or(crate::ColorScheme::Light))
    }
}

fn parse_place_items(
    input: &mut Parser<'_, '_>,
) -> Result<(AlignItems, JustifyItems), CssParseError> {
    let first = input
        .expect_ident()
        .map_err(|_| CssParseError)?
        .to_ascii_lowercase();
    let align = match first.as_str() {
        "stretch" => AlignItems::Stretch,
        "start" | "flex-start" | "self-start" => AlignItems::FlexStart,
        "end" | "flex-end" | "self-end" => AlignItems::FlexEnd,
        "center" => AlignItems::Center,
        "baseline" => AlignItems::Baseline,
        _ => return Err(CssParseError),
    };
    let second = if input.is_exhausted() {
        first
    } else {
        let s = input
            .expect_ident()
            .map_err(|_| CssParseError)?
            .to_ascii_lowercase();
        if !input.is_exhausted() {
            return Err(CssParseError);
        }
        s
    };
    let justify = match second.as_str() {
        "stretch" => JustifyItems::Stretch,
        "start" | "flex-start" | "self-start" | "left" | "baseline" => JustifyItems::Start,
        "end" | "flex-end" | "self-end" | "right" => JustifyItems::End,
        "center" => JustifyItems::Center,
        _ => return Err(CssParseError),
    };
    Ok((align, justify))
}

fn parse_place_content(
    input: &mut Parser<'_, '_>,
) -> Result<(AlignContent, JustifyContent), CssParseError> {
    let first = input
        .expect_ident()
        .map_err(|_| CssParseError)?
        .to_ascii_lowercase();
    let align = match first.as_str() {
        "stretch" => AlignContent::Stretch,
        "start" | "flex-start" => AlignContent::FlexStart,
        "end" | "flex-end" => AlignContent::FlexEnd,
        "center" => AlignContent::Center,
        "space-between" => AlignContent::SpaceBetween,
        "space-around" => AlignContent::SpaceAround,
        "space-evenly" => AlignContent::SpaceEvenly,
        _ => return Err(CssParseError),
    };
    let second = if input.is_exhausted() {
        first
    } else {
        let s = input
            .expect_ident()
            .map_err(|_| CssParseError)?
            .to_ascii_lowercase();
        if !input.is_exhausted() {
            return Err(CssParseError);
        }
        s
    };
    let justify = match second.as_str() {
        "stretch" => JustifyContent::Stretch,
        "start" | "flex-start" | "left" => JustifyContent::FlexStart,
        "end" | "flex-end" | "right" => JustifyContent::FlexEnd,
        "center" => JustifyContent::Center,
        "space-between" => JustifyContent::SpaceBetween,
        "space-around" => JustifyContent::SpaceAround,
        "space-evenly" => JustifyContent::SpaceEvenly,
        _ => return Err(CssParseError),
    };
    Ok((align, justify))
}

fn parse_place_self(input: &mut Parser<'_, '_>) -> Result<(AlignSelf, JustifySelf), CssParseError> {
    let first = input
        .expect_ident()
        .map_err(|_| CssParseError)?
        .to_ascii_lowercase();
    let align = match first.as_str() {
        "auto" => AlignSelf::Auto,
        "stretch" => AlignSelf::Stretch,
        "start" | "flex-start" | "self-start" => AlignSelf::FlexStart,
        "end" | "flex-end" | "self-end" => AlignSelf::FlexEnd,
        "center" => AlignSelf::Center,
        "baseline" => AlignSelf::Baseline,
        _ => return Err(CssParseError),
    };
    let second = if input.is_exhausted() {
        first
    } else {
        let s = input
            .expect_ident()
            .map_err(|_| CssParseError)?
            .to_ascii_lowercase();
        if !input.is_exhausted() {
            return Err(CssParseError);
        }
        s
    };
    let justify = match second.as_str() {
        "auto" => JustifySelf::Auto,
        "stretch" => JustifySelf::Stretch,
        "start" | "flex-start" | "self-start" | "left" | "baseline" => JustifySelf::Start,
        "end" | "flex-end" | "self-end" | "right" => JustifySelf::End,
        "center" => JustifySelf::Center,
        _ => return Err(CssParseError),
    };
    Ok((align, justify))
}

fn parse_text_wrap(
    input: &mut Parser<'_, '_>,
) -> Result<(crate::TextWrapMode, crate::TextWrapStyle), CssParseError> {
    let ident = input
        .expect_ident()
        .map_err(|_| CssParseError)?
        .to_ascii_lowercase();
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    match ident.as_str() {
        "wrap" => Ok((crate::TextWrapMode::Wrap, crate::TextWrapStyle::Auto)),
        "nowrap" => Ok((crate::TextWrapMode::NoWrap, crate::TextWrapStyle::Auto)),
        "balance" => Ok((crate::TextWrapMode::Wrap, crate::TextWrapStyle::Balance)),
        "pretty" => Ok((crate::TextWrapMode::Wrap, crate::TextWrapStyle::Pretty)),
        "stable" => Ok((crate::TextWrapMode::Wrap, crate::TextWrapStyle::Stable)),
        _ => Err(CssParseError),
    }
}

fn parse_text_wrap_mode(input: &mut Parser<'_, '_>) -> Result<crate::TextWrapMode, CssParseError> {
    let ident = input
        .expect_ident()
        .map_err(|_| CssParseError)?
        .to_ascii_lowercase();
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    match ident.as_str() {
        "wrap" => Ok(crate::TextWrapMode::Wrap),
        "nowrap" => Ok(crate::TextWrapMode::NoWrap),
        _ => Err(CssParseError),
    }
}

fn parse_text_wrap_style(
    input: &mut Parser<'_, '_>,
) -> Result<crate::TextWrapStyle, CssParseError> {
    let ident = input
        .expect_ident()
        .map_err(|_| CssParseError)?
        .to_ascii_lowercase();
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    match ident.as_str() {
        "auto" => Ok(crate::TextWrapStyle::Auto),
        "balance" => Ok(crate::TextWrapStyle::Balance),
        "pretty" => Ok(crate::TextWrapStyle::Pretty),
        "stable" => Ok(crate::TextWrapStyle::Stable),
        _ => Err(CssParseError),
    }
}

#[allow(clippy::too_many_lines)]
fn is_supported_property_name(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "display"
            | "color-scheme"
            | "translate"
            | "scale"
            | "rotate"
            | "filter"
            | "place-items"
            | "place-content"
            | "place-self"
            | "text-wrap"
            | "text-wrap-mode"
            | "text-wrap-style"
            | "box-sizing"
            | "width"
            | "inline-size"
            | "height"
            | "block-size"
            | "min-width"
            | "min-inline-size"
            | "max-width"
            | "max-inline-size"
            | "min-height"
            | "min-block-size"
            | "max-height"
            | "max-block-size"
            | "aspect-ratio"
            | "color"
            | "background"
            | "background-color"
            | "background-image"
            | "background-size"
            | "background-position"
            | "background-repeat"
            | "background-clip"
            | "background-origin"
            | "box-shadow"
            | "opacity"
            | "visibility"
            | "overflow"
            | "overflow-x"
            | "overflow-y"
            | "transform"
            | "transform-origin"
            | "font-family"
            | "font-size"
            | "font-weight"
            | "font-style"
            | "line-height"
            | "letter-spacing"
            | "direction"
            | "unicode-bidi"
            | "text-align"
            | "text-align-last"
            | "text-underline-offset"
            | "tab-size"
            | "text-transform"
            | "text-decoration"
            | "text-decoration-line"
            | "text-decoration-style"
            | "text-decoration-color"
            | "text-decoration-thickness"
            | "white-space"
            | "overflow-wrap"
            | "word-wrap"
            | "word-break"
            | "text-indent"
            | "list-style"
            | "list-style-type"
            | "list-style-position"
            | "list-style-image"
            | "vertical-align"
            | "margin"
            | "margin-top"
            | "margin-right"
            | "margin-bottom"
            | "margin-left"
            | "margin-inline-start"
            | "margin-inline-end"
            | "margin-block-start"
            | "margin-block-end"
            | "padding"
            | "padding-top"
            | "padding-right"
            | "padding-bottom"
            | "padding-left"
            | "padding-inline-start"
            | "padding-inline-end"
            | "padding-block-start"
            | "padding-block-end"
            | "border"
            | "border-top"
            | "border-right"
            | "border-bottom"
            | "border-left"
            | "border-inline-start"
            | "border-inline-end"
            | "border-width"
            | "border-top-width"
            | "border-right-width"
            | "border-bottom-width"
            | "border-left-width"
            | "border-style"
            | "border-top-style"
            | "border-right-style"
            | "border-bottom-style"
            | "border-left-style"
            | "border-color"
            | "border-top-color"
            | "border-right-color"
            | "border-bottom-color"
            | "border-left-color"
            | "border-radius"
            | "border-top-left-radius"
            | "border-top-right-radius"
            | "border-bottom-right-radius"
            | "border-bottom-left-radius"
            | "border-collapse"
            | "border-spacing"
            | "table-layout"
            | "caption-side"
            | "flex-direction"
            | "flex-wrap"
            | "flex-flow"
            | "flex-grow"
            | "flex-shrink"
            | "flex-basis"
            | "flex"
            | "justify-content"
            | "align-items"
            | "align-self"
            | "align-content"
            | "justify-items"
            | "justify-self"
            | "gap"
            | "grid-gap"
            | "row-gap"
            | "grid-row-gap"
            | "column-gap"
            | "grid-column-gap"
            | "order"
            | "grid-template-columns"
            | "grid-template-rows"
            | "grid-template-areas"
            | "grid-area"
            | "margin-inline"
            | "margin-block"
            | "padding-inline"
            | "padding-block"
            | "inset-inline"
            | "inset-inline-start"
            | "inset-inline-end"
            | "inset-block"
            | "inset-block-start"
            | "inset-block-end"
            | "border-inline"
            | "border-block"
            | "border-block-start"
            | "border-block-end"
            | "border-inline-width"
            | "border-block-width"
            | "border-inline-start-width"
            | "border-inline-end-width"
            | "border-block-start-width"
            | "border-block-end-width"
            | "border-inline-style"
            | "border-block-style"
            | "border-inline-start-style"
            | "border-inline-end-style"
            | "border-block-start-style"
            | "border-block-end-style"
            | "border-inline-color"
            | "border-block-color"
            | "border-inline-start-color"
            | "border-inline-end-color"
            | "border-block-start-color"
            | "border-block-end-color"
            | "border-start-start-radius"
            | "border-start-end-radius"
            | "border-end-start-radius"
            | "border-end-end-radius"
            | "grid-auto-columns"
            | "grid-auto-rows"
            | "grid-auto-flow"
            | "grid-column"
            | "grid-column-start"
            | "grid-column-end"
            | "grid-row"
            | "grid-row-start"
            | "grid-row-end"
            | "object-fit"
            | "object-position"
            | "page"
            | "position"
            | "top"
            | "right"
            | "bottom"
            | "left"
            | "inset"
            | "z-index"
            | "float"
            | "clear"
            | "string-set"
            | "content"
            | "bookmark-level"
            | "bookmark-label"
            | "bookmark-state"
            | "counter-reset"
            | "counter-increment"
            | "break-before"
            | "page-break-before"
            | "break-after"
            | "page-break-after"
            | "break-inside"
            | "page-break-inside"
            | "orphans"
            | "widows"
            | "column-count"
            | "column-width"
            | "columns"
            | "column-rule"
            | "column-rule-width"
            | "column-rule-style"
            | "column-rule-color"
            | "column-span"
            | "column-fill"
            | "hyphens"
            | "font-feature-settings"
            | "font-variant-numeric"
            | "font-variation-settings"
            | "word-spacing"
            | "box-decoration-break"
            | "text-overflow"
            | "text-shadow"
            | "mix-blend-mode"
            | "-weasy-bookmark-level"
            | "-weasy-bookmark-label"
            | "-weasy-bookmark-state"
            | "outline"
            | "outline-width"
            | "outline-style"
            | "outline-color"
            | "outline-offset"
            | "clip-path"
            | "container-type"
            | "container-name"
            | "container"
            | "fill"
            | "stroke"
            | "stroke-width"
            | "fill-opacity"
            | "stroke-opacity"
            | "empty-cells"
            | "line-clamp"
            | "-webkit-line-clamp"
    )
}

/// Un-resolved `text-underline-offset` from CSS parsing.
#[derive(Debug, Clone, PartialEq)]
pub enum RawTextUnderlineOffset {
    Auto,
    Length(Length),
}

/// Un-resolved `tab-size` from CSS parsing.
#[derive(Debug, Clone, PartialEq)]
pub enum RawTabSize {
    Number(f32),
    Length(Length),
}

fn parse_text_align_last(
    input: &mut Parser<'_, '_>,
) -> Result<crate::TextAlignLast, crate::CssParseError> {
    let ident = input.expect_ident().map_err(|_| crate::CssParseError)?;
    if ident.eq_ignore_ascii_case("auto") {
        Ok(crate::TextAlignLast::Auto)
    } else if ident.eq_ignore_ascii_case("start") {
        Ok(crate::TextAlignLast::Start)
    } else if ident.eq_ignore_ascii_case("end") {
        Ok(crate::TextAlignLast::End)
    } else if ident.eq_ignore_ascii_case("left") {
        Ok(crate::TextAlignLast::Left)
    } else if ident.eq_ignore_ascii_case("right") {
        Ok(crate::TextAlignLast::Right)
    } else if ident.eq_ignore_ascii_case("center") {
        Ok(crate::TextAlignLast::Center)
    } else if ident.eq_ignore_ascii_case("justify") {
        Ok(crate::TextAlignLast::Justify)
    } else {
        Err(crate::CssParseError)
    }
}

fn parse_text_underline_offset(
    input: &mut Parser<'_, '_>,
) -> Result<RawTextUnderlineOffset, crate::CssParseError> {
    if input.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
        return Ok(RawTextUnderlineOffset::Auto);
    }
    parse_length(input).map(RawTextUnderlineOffset::Length)
}

fn parse_tab_size(input: &mut Parser<'_, '_>) -> Result<RawTabSize, crate::CssParseError> {
    if let Ok(num) = input.try_parse(Parser::expect_number) {
        if num >= 0.0 && num.is_finite() {
            return Ok(RawTabSize::Number(num));
        }
        return Err(crate::CssParseError);
    }
    let len = parse_length(input)?;
    let is_negative = match &len {
        Length::Pt(v)
        | Length::Px(v)
        | Length::Mm(v)
        | Length::Cm(v)
        | Length::In(v)
        | Length::Pc(v)
        | Length::Q(v)
        | Length::Em(v)
        | Length::Rem(v)
        | Length::Ch(v)
        | Length::Ex(v)
        | Length::Lh(v)
        | Length::Rlh(v)
        | Length::Vw(v)
        | Length::Vh(v)
        | Length::Vmin(v)
        | Length::Vmax(v)
        | Length::Percent(v) => *v < 0.0,
        Length::Zero | Length::Calc(_) => false,
    };
    if is_negative {
        return Err(crate::CssParseError);
    }
    Ok(RawTabSize::Length(len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Color;

    #[test]
    fn parses_page_rules_with_nested_margin_boxes() {
        let css = r#"
            @page {
                size: letter landscape;
                margin: 25mm 20mm;
                @top-left { content: "HEADER"; font-size: 8pt; }
                @bottom-center { content: "Page " counter(page) " of " counter(pages); }
            }
            @page :first {
                margin-top: 10mm;
                @top-left { content: none; }
            }
            @page chapter:left {
                margin-left: 30mm;
                @top-left-corner { content: string(chapter, first); }
            }
        "#;
        let sheet = parse_stylesheet(css);
        assert_eq!(sheet.page_rules.len(), 3);
        assert_eq!(sheet.page_rules[0].selectors, vec![PageSelector::default()]);
        assert_eq!(sheet.page_rules[0].size, Some(PageSize::LETTER.landscape()));
        assert_eq!(sheet.page_rules[0].margin_top, Some(Length::Mm(25.0)));
        assert_eq!(sheet.page_rules[0].margin_right, Some(Length::Mm(20.0)));
        assert_eq!(sheet.page_rules[0].margin_boxes.len(), 2);
        assert_eq!(
            sheet.page_rules[0].margin_boxes[0].kind,
            MarginBoxKind::TopLeft
        );
        assert_eq!(
            sheet.page_rules[0].margin_boxes[1].kind,
            MarginBoxKind::BottomCenter
        );
        assert_eq!(
            sheet.page_rules[1].selectors,
            vec![PageSelector {
                name: None,
                pseudos: vec![PagePseudo::First]
            }]
        );
        assert_eq!(sheet.page_rules[1].margin_top, Some(Length::Mm(10.0)));
        assert_eq!(sheet.page_rules[1].margin_boxes.len(), 1);
        assert_eq!(
            sheet.page_rules[2].selectors,
            vec![PageSelector {
                name: Some(String::from("chapter")),
                pseudos: vec![PagePseudo::Left]
            }]
        );
        assert_eq!(
            sheet.page_rules[2].margin_boxes[0].kind,
            MarginBoxKind::TopLeftCorner
        );
    }

    #[test]
    fn parses_media_print_and_skips_screen() {
        let css = r"
            @media print { p { color: #ff0000; } }
            @media screen { p { color: #00ff00; } }
        ";
        let sheet = parse_stylesheet(css);
        assert_eq!(sheet.rules.len(), 1);
        assert_eq!(
            sheet.rules[0].declarations[0].property,
            Property::Color(ColorValue::Color(Color::rgb(255, 0, 0)))
        );
    }

    #[test]
    fn parses_important_and_inline_declarations() {
        let decls =
            parse_inline_declarations("color: rgb(10, 20, 30) !important; padding: 4pt 8pt");
        assert_eq!(decls.len(), 2);
        assert!(decls[0].important);
        assert_eq!(
            decls[0].property,
            Property::Color(ColorValue::Color(Color::rgb(10, 20, 30)))
        );
        assert!(!decls[1].important);
    }

    #[test]
    fn parses_font_face_rules_and_sources() {
        let css = r#"
            @font-face {
                font-family: "Brand Display";
                src: local("Brand Display"),
                     url("fonts/brand.woff2") format("woff2"),
                     url(data:font/ttf;base64,AAAA) format("truetype");
                font-weight: 400 700;
                font-style: italic;
                font-display: swap;
            }
            @media print {
                @font-face {
                    font-family: PrintMono;
                    src: url('mono.otf') format(opentype);
                    font-weight: bold;
                }
            }
        "#;
        let sheet = parse_stylesheet(css);
        assert_eq!(sheet.font_faces.len(), 2);

        let f0 = &sheet.font_faces[0];
        assert_eq!(f0.family, "Brand Display");
        assert_eq!(f0.weight, Some((400, 700)));
        assert_eq!(f0.style, Some(FontStyle::Italic));
        assert_eq!(
            f0.sources,
            vec![
                FontFaceSrc::Local(String::from("Brand Display")),
                FontFaceSrc::Url {
                    url: String::from("fonts/brand.woff2"),
                    format: Some(String::from("woff2")),
                },
                FontFaceSrc::Url {
                    url: String::from("data:font/ttf;base64,AAAA"),
                    format: Some(String::from("truetype")),
                },
            ]
        );

        let f1 = &sheet.font_faces[1];
        assert_eq!(f1.family, "PrintMono");
        assert_eq!(f1.weight, Some((700, 700)));
        assert_eq!(f1.sources.len(), 1);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn parses_layers_supports_nesting_and_prepress_page_descriptors() {
        let css = r#"
            @layer reset, base, theme;
            @layer base.forms {
                input { color: black; }
            }
            @layer {
                p { margin: 0; }
            }
            @supports (display: grid) and (not (bogus-prop: 1px)) {
                .ok { display: grid; }
            }
            @supports not (bogus-prop: 1px) {
                .not-ok { color: #000; }
            }
            @supports (bogus-prop: 1px) or (color: device-cmyk(0 1 1 0)) {
                .cmyk-ok { color: device-cmyk(0 1 1 0); }
            }
            @supports (display: bogus) or (columns: 2 100pt) {
                .fallback { columns: 2 100pt; }
            }
            @supports (display: grid) and (display: flex) or (display: block) {
                .mixed-invalid { color: red; }
            }
            @supports (color: var(--brand)) {
                .var-ok { color: #112233; }
            }
            @supports (not-real: var(--brand)) {
                .var-bad { color: red; }
            }
            @page {
                size: A4;
                bleed: 3mm;
                marks: crop cross;
            }
            .card {
                color: #111;
                & .title { font-weight: bold; }
                &.active { color: #00f; }
                > p { margin: 4pt; }
                span:first-child { letter-spacing: 0.5pt; }
                span[data-x="&"] { opacity: 0.5; }
                &:not(.disabled) { opacity: 1; }
                @media print {
                    padding: 8pt;
                    .note { font-size: 9pt; }
                }
                @supports (text-overflow: ellipsis) {
                    text-overflow: ellipsis;
                }
                margin-top: 2pt;
            }
        "#;
        let sheet = parse_stylesheet(css);
        assert!(sheet.layers.contains(&String::from("reset")));
        assert!(sheet.layers.contains(&String::from("base")));
        assert!(sheet.layers.contains(&String::from("theme")));
        assert!(sheet.layers.contains(&String::from("base.forms")));
        assert!(sheet.layers.iter().any(|l| l.starts_with("\0anon_")));

        // `@page` pre-press descriptors.
        assert_eq!(sheet.page_rules.len(), 1);
        assert_eq!(
            sheet.page_rules[0].bleed,
            Some(RawPageBleed::Length(Length::Mm(3.0)))
        );
        assert_eq!(
            sheet.page_rules[0].marks,
            Some(PageMarks {
                crop: true,
                cross: true
            })
        );

        // `@supports` filtering.
        let has_class = |cls: &str| {
            sheet.rules.iter().any(|r| {
                r.selectors.iter().any(|s| {
                    s.first.classes.iter().any(|c| c == cls)
                        || s.rest
                            .iter()
                            .any(|(_, c)| c.classes.iter().any(|x| x == cls))
                })
            })
        };
        assert!(has_class("ok"));
        assert!(has_class("not-ok"));
        assert!(has_class("cmyk-ok"));
        assert!(has_class("fallback"));
        assert!(!has_class("mixed-invalid"));
        assert!(has_class("var-ok"));
        assert!(!has_class("var-bad"));

        // CSS nesting desugaring.
        assert!(has_class("title"));
        assert!(has_class("active"));
        assert!(has_class("note"));
        assert!(sheet.rules.iter().any(|r| {
            r.selectors.iter().any(|s| {
                s.rest.len() == 1
                    && s.rest[0].1.tag.as_deref() == Some("span")
                    && s.rest[0]
                        .1
                        .pseudos
                        .contains(&crate::selector::PseudoClass::FirstChild)
            })
        }));
        assert!(sheet.rules.iter().any(|r| {
            r.selectors.iter().any(|s| {
                s.first
                    .pseudos
                    .iter()
                    .any(|p| matches!(p, crate::selector::PseudoClass::Is(_)))
                    && s.first
                        .pseudos
                        .iter()
                        .any(|p| matches!(p, crate::selector::PseudoClass::Not(_)))
            })
        }));
        let active_rule = sheet
            .rules
            .iter()
            .find(|r| {
                r.selectors[0]
                    .first
                    .pseudos
                    .iter()
                    .any(|p| matches!(p, crate::selector::PseudoClass::Is(list) if list[0].first.classes.contains(&String::from("card"))))
                    && r.selectors[0]
                        .first
                        .classes
                        .contains(&String::from("active"))
            })
            .expect("expected :is(.card).active rule");
        assert_eq!(active_rule.declarations.len(), 1);

        // Trailing declaration after nested rules kept as separate rule in source order.
        let last_rule = sheet.rules.last().unwrap();
        assert_eq!(
            last_rule.selectors[0].first.classes,
            vec![String::from("card")]
        );
        assert!(matches!(
            last_rule.declarations[0].property,
            Property::MarginTop(_)
        ));
    }

    #[test]
    fn wraps_single_tag_nesting_parent_in_is_and_bounds_substitution_depth() {
        let css = r"
            div {
                .active& { color: red; }
                #hero& { color: blue; }
                :first-child& { color: green; }
            }
        ";
        let sheet = parse_stylesheet(css);
        assert_eq!(sheet.rules.len(), 3);
        for rule in &sheet.rules {
            let sel = &rule.selectors[0];
            assert!(
                sel.first
                    .pseudos
                    .iter()
                    .any(|p| matches!(p, crate::selector::PseudoClass::Is(list) if list[0].first.tag.as_deref() == Some("div"))),
                "expected :is(div) in nested selector, got {sel:?}"
            );
        }
        assert_eq!(
            sheet.rules[0].selectors[0].first.classes,
            vec![String::from("active")]
        );
        assert_eq!(
            sheet.rules[1].selectors[0]
                .first
                .ids
                .first()
                .map(String::as_str),
            Some("hero")
        );
        assert!(
            sheet.rules[2].selectors[0]
                .first
                .pseudos
                .contains(&crate::selector::PseudoClass::FirstChild)
        );

        let deep = format!(
            "{}&{}",
            ":is(".repeat(MAX_NESTING_DEPTH + 4),
            ")".repeat(MAX_NESTING_DEPTH + 4)
        );
        assert!(substitute_nesting_selector(&deep, ":is(div)", 0).is_none());
    }

    #[test]
    fn supports_extract_import_after_layer_statement() {
        let css = r#"@layer reset, base; @import "print.css" print; body { color: black; }"#;
        assert_eq!(extract_import_urls(css), vec![String::from("print.css")]);
    }

    #[test]
    fn media_compound_feature_queries_and_import_layer() {
        let css = r#"
            @import "bare.css" layer;
            @import "named.css" layer(base);
            @import "print-layered.css" layer(a.b) print;
            @import "screen-layered.css" layer(a.b) screen;
            @import "feat-layered.css" layer(ui) (min-width: 100px) and (max-width: 800px);
            @media (min-width: 100px) and (max-width: 800px) { .a { color: red; } }
            @media not print, screen { .b { color: blue; } }
            @media screen, (max-width: 800px) { .c { color: green; } }
            @media not screen and (min-width: 100px) { .d { color: black; } }
            @media screen and (min-width: 100px) { .e { color: gray; } }
        "#;
        assert_eq!(
            extract_import_urls(css),
            vec![
                String::from("bare.css"),
                String::from("named.css"),
                String::from("print-layered.css"),
                String::from("feat-layered.css"),
            ]
        );
        let sheet = parse_stylesheet(css);
        let matched_classes: Vec<&str> = sheet
            .rules
            .iter()
            .filter_map(|r| r.selectors[0].first.classes.first().map(String::as_str))
            .collect();
        assert_eq!(matched_classes, vec!["a", "c", "d"]);
    }

    const IMPORTANT_PROPERTY_CASES: &[(&str, &str)] = &[
        ("display", "flex"),
        ("box-sizing", "border-box"),
        ("width", "100px"),
        ("inline-size", "100px"),
        ("height", "50px"),
        ("block-size", "50px"),
        ("min-width", "10px"),
        ("min-inline-size", "10px"),
        ("max-width", "200px"),
        ("max-inline-size", "none"),
        ("min-height", "10px"),
        ("min-block-size", "10px"),
        ("max-height", "200px"),
        ("max-block-size", "none"),
        ("aspect-ratio", "16 / 9"),
        ("color", "rgb(255, 0, 0)"),
        (
            "background",
            "linear-gradient(red, blue) no-repeat content-box",
        ),
        ("background-color", "#123456"),
        (
            "background-image",
            "linear-gradient(red, blue), radial-gradient(white, black)",
        ),
        ("background-size", "cover"),
        ("background-position", "center top"),
        ("background-repeat", "no-repeat"),
        ("background-clip", "padding-box"),
        ("background-origin", "content-box"),
        ("color-scheme", "light dark"),
        ("translate", "10px 20px"),
        ("scale", "1.5 2"),
        ("rotate", "45deg"),
        ("filter", "opacity(0.5) drop-shadow(1px 2px 3px black)"),
        ("place-items", "center start"),
        ("place-content", "space-between center"),
        ("place-self", "end center"),
        ("text-wrap", "balance"),
        ("text-wrap-mode", "nowrap"),
        ("text-wrap-style", "balance"),
        (
            "box-shadow",
            "0 2px 4px rgba(0, 0, 0, 0.2), inset 0 1px 0 white",
        ),
        ("opacity", "0.5"),
        ("visibility", "hidden"),
        ("overflow", "hidden auto"),
        ("overflow-x", "scroll"),
        ("overflow-y", "clip"),
        ("transform", "translateX(10px) rotate(15deg)"),
        ("transform-origin", "left top"),
        ("font-family", "\"Inter\", sans-serif"),
        ("font-size", "14pt"),
        ("font-weight", "700"),
        ("font-style", "italic"),
        ("line-height", "1.5"),
        ("letter-spacing", "1px"),
        ("direction", "rtl"),
        ("unicode-bidi", "isolate"),
        ("text-align", "justify"),
        ("text-align-last", "right"),
        ("text-underline-offset", "2px"),
        ("tab-size", "4"),
        ("text-transform", "uppercase"),
        ("text-decoration", "underline wavy red 2px"),
        ("text-decoration-line", "underline line-through"),
        ("text-decoration-style", "dashed"),
        ("text-decoration-color", "blue"),
        ("text-decoration-thickness", "2px"),
        ("white-space", "pre-wrap"),
        ("overflow-wrap", "break-word"),
        ("word-wrap", "break-word"),
        ("word-break", "break-all"),
        ("text-indent", "2em"),
        ("list-style", "square inside"),
        ("list-style-type", "lower-roman"),
        ("list-style-position", "inside"),
        ("list-style-image", "none"),
        ("vertical-align", "middle"),
        ("margin", "1px 2px 3px 4px"),
        ("margin-top", "5px"),
        ("margin-right", "5px"),
        ("margin-bottom", "5px"),
        ("margin-left", "5px"),
        ("margin-inline", "4px 8px"),
        ("margin-block", "4px 8px"),
        ("margin-inline-start", "4px"),
        ("margin-inline-end", "4px"),
        ("margin-block-start", "4px"),
        ("margin-block-end", "4px"),
        ("padding", "1px 2px 3px 4px"),
        ("padding-top", "5px"),
        ("padding-right", "5px"),
        ("padding-bottom", "5px"),
        ("padding-left", "5px"),
        ("padding-inline", "4px 8px"),
        ("padding-block", "4px 8px"),
        ("padding-inline-start", "4px"),
        ("padding-inline-end", "4px"),
        ("padding-block-start", "4px"),
        ("padding-block-end", "4px"),
        ("border", "1px solid red"),
        ("border-top", "1px solid red"),
        ("border-right", "1px solid red"),
        ("border-bottom", "1px solid red"),
        ("border-left", "1px solid red"),
        ("border-inline", "1px solid red"),
        ("border-block", "1px solid red"),
        ("border-inline-start", "1px solid red"),
        ("border-inline-end", "1px solid red"),
        ("border-block-start", "1px solid red"),
        ("border-block-end", "1px solid red"),
        ("border-inline-width", "2px"),
        ("border-block-width", "2px"),
        ("border-inline-start-width", "2px"),
        ("border-inline-end-width", "2px"),
        ("border-block-start-width", "2px"),
        ("border-block-end-width", "2px"),
        ("border-inline-style", "dotted"),
        ("border-block-style", "dashed"),
        ("border-inline-start-style", "solid"),
        ("border-inline-end-style", "solid"),
        ("border-block-start-style", "solid"),
        ("border-block-end-style", "solid"),
        ("border-inline-color", "green"),
        ("border-block-color", "green"),
        ("border-inline-start-color", "green"),
        ("border-inline-end-color", "green"),
        ("border-block-start-color", "green"),
        ("border-block-end-color", "green"),
        ("border-start-start-radius", "4px"),
        ("border-start-end-radius", "4px"),
        ("border-end-start-radius", "4px"),
        ("border-end-end-radius", "4px"),
        ("border-width", "1px 2px 3px 4px"),
        ("border-top-width", "2px"),
        ("border-right-width", "2px"),
        ("border-bottom-width", "2px"),
        ("border-left-width", "2px"),
        ("border-style", "solid"),
        ("border-top-style", "dashed"),
        ("border-right-style", "dashed"),
        ("border-bottom-style", "dashed"),
        ("border-left-style", "dashed"),
        ("border-color", "red"),
        ("border-top-color", "red"),
        ("border-right-color", "red"),
        ("border-bottom-color", "red"),
        ("border-left-color", "red"),
        ("border-radius", "4px 8px"),
        ("border-top-left-radius", "4px"),
        ("border-top-right-radius", "4px"),
        ("border-bottom-right-radius", "4px"),
        ("border-bottom-left-radius", "4px"),
        ("border-collapse", "collapse"),
        ("border-spacing", "2px 4px"),
        ("table-layout", "fixed"),
        ("caption-side", "bottom"),
        ("flex-direction", "column"),
        ("flex-wrap", "wrap"),
        ("flex-flow", "row wrap"),
        ("flex-grow", "2"),
        ("flex-shrink", "0"),
        ("flex-basis", "50%"),
        ("flex", "1 0 auto"),
        ("justify-content", "space-between"),
        ("align-items", "center"),
        ("align-self", "flex-end"),
        ("align-content", "stretch"),
        ("justify-items", "center"),
        ("justify-self", "start"),
        ("gap", "8px 16px"),
        ("grid-gap", "8px 16px"),
        ("row-gap", "8px"),
        ("grid-row-gap", "8px"),
        ("column-gap", "16px"),
        ("grid-column-gap", "16px"),
        ("order", "3"),
        ("grid-template-columns", "repeat(2, 1fr) 100px"),
        ("grid-template-rows", "minmax(20px, auto) 1fr"),
        ("grid-template-areas", "\"a b\" \"c d\""),
        ("grid-area", "a"),
        ("grid-auto-columns", "100px auto"),
        ("grid-auto-rows", "minmax(10px, auto)"),
        ("grid-auto-flow", "row dense"),
        ("grid-column", "1 / span 2"),
        ("grid-column-start", "1"),
        ("grid-column-end", "span 2"),
        ("grid-row", "2 / 4"),
        ("grid-row-start", "2"),
        ("grid-row-end", "4"),
        ("object-fit", "cover"),
        ("object-position", "center bottom"),
        ("page", "landscape"),
        ("position", "absolute"),
        ("top", "10px"),
        ("right", "10px"),
        ("bottom", "10px"),
        ("left", "10px"),
        ("inset", "1px 2px 3px 4px"),
        ("inset-inline", "4px 8px"),
        ("inset-inline-start", "4px"),
        ("inset-inline-end", "4px"),
        ("inset-block", "4px 8px"),
        ("inset-block-start", "4px"),
        ("inset-block-end", "4px"),
        ("z-index", "10"),
        ("float", "left"),
        ("clear", "both"),
        ("string-set", "chapter content()"),
        ("content", "\"hello\" \" world\""),
        ("bookmark-level", "2"),
        ("-weasy-bookmark-level", "2"),
        ("bookmark-label", "content()"),
        ("-weasy-bookmark-label", "content()"),
        ("bookmark-state", "open"),
        ("-weasy-bookmark-state", "closed"),
        ("counter-reset", "chapter 1 section 0"),
        ("counter-increment", "chapter 1"),
        ("break-before", "page"),
        ("page-break-before", "always"),
        ("break-after", "avoid"),
        ("page-break-after", "avoid"),
        ("break-inside", "avoid"),
        ("page-break-inside", "avoid"),
        ("orphans", "3"),
        ("widows", "3"),
        ("column-count", "3"),
        ("column-width", "12em"),
        ("columns", "3 12em"),
        ("column-rule", "1px solid gray"),
        ("column-rule-width", "2px"),
        ("column-rule-style", "dotted"),
        ("column-rule-color", "gray"),
        ("column-span", "all"),
        ("column-fill", "balance"),
        ("hyphens", "auto"),
        ("font-feature-settings", "\"liga\" 1, \"kern\" 0"),
        ("font-variant-numeric", "tabular-nums lining-nums"),
        ("font-variation-settings", "\"wght\" 600, \"wdth\" 90"),
        ("word-spacing", "2px"),
        ("box-decoration-break", "clone"),
        ("text-overflow", "ellipsis"),
        ("text-shadow", "1px 1px 2px black, 0 0 1px red"),
        ("mix-blend-mode", "multiply"),
        ("outline", "2px dashed blue"),
        ("outline-width", "2px"),
        ("outline-style", "dashed"),
        ("outline-color", "blue"),
        ("outline-offset", "3px"),
        ("clip-path", "inset(10px 20px round 4px)"),
        ("container-type", "inline-size"),
        ("container-name", "card sidebar"),
        ("container", "card / inline-size"),
        ("fill", "#ff0000"),
        ("stroke", "#0000ff"),
        ("stroke-width", "2px"),
        ("fill-opacity", "0.8"),
        ("stroke-opacity", "0.6"),
        ("empty-cells", "hide"),
        ("line-clamp", "3"),
        ("-webkit-line-clamp", "3"),
    ];

    #[test]
    fn important_works_across_every_supported_property() {
        for &(prop, value) in IMPORTANT_PROPERTY_CASES {
            let css = format!("p {{ {prop}: {value} !important; }}");
            let sheet = parse_stylesheet(&css);
            assert_eq!(sheet.rules.len(), 1, "rule failed for {prop}: {value}");
            assert_eq!(
                sheet.rules[0].declarations.len(),
                1,
                "declaration failed with !important for {prop}: {value}"
            );
            assert!(
                sheet.rules[0].declarations[0].important,
                "!important flag lost for {prop}: {value}"
            );

            let inline = parse_inline_declarations(&format!("{prop}: {value} !important"));
            assert_eq!(
                inline.len(),
                1,
                "inline !important failed for {prop}: {value}"
            );
            assert!(
                inline[0].important,
                "inline !important flag lost for {prop}: {value}"
            );
        }

        // Verify @page geometry, trailing garbage rejection, @footnote, and margin boxes.
        let page_css = r#"
            @page {
                size: A4 landscape !important;
                margin: 10mm 20mm !important;
                margin-top: 15mm bogus;
                bleed: 3mm !important;
                marks: crop cross !important;
                @footnote {
                    padding-top: 8pt !important;
                    border-top: none !important;
                }
                @top-left {
                    content: "Hdr" !important;
                }
            }
        "#;
        let page_sheet = parse_stylesheet(page_css);
        let pr = &page_sheet.page_rules[0];
        // `margin-top: 15mm bogus` must be rejected; the 4 valid geometry decls stay important.
        assert_eq!(pr.geometry_decls.len(), 4);
        assert!(pr.geometry_decls.iter().all(|d| d.important));
        assert!(pr.footnote_area.iter().all(|d| d.important));
        assert_eq!(pr.footnote_area.len(), 2);
        assert!(pr.margin_boxes[0].declarations.iter().all(|d| d.important));
    }
}
