//! CSS Paged Media values, stylesheet parsing, `@page` rules, selector matching,
//! and style cascading for Pagedom.
//!
//! All internal layout coordinates use **PDF points** (`1 pt = 1/72 inch`).
//! CSS pixels follow the W3C standard ratio (`96 px = 72 pt`, so `1 px = 0.75 pt`).

pub mod calc;
pub mod cascade;
mod color4;
pub mod container;
pub mod counter_style;
pub mod modern;
pub mod parser;
pub mod property;
pub mod selector;
pub mod values;
mod vars;
pub mod visual;

use std::sync::{Arc, OnceLock};

fn default_font_family() -> Arc<[String]> {
    static DEFAULT: OnceLock<Arc<[String]>> = OnceLock::new();
    Arc::clone(DEFAULT.get_or_init(|| Arc::from([String::from("sans-serif")])))
}

pub use calc::CalcExpr;
pub use cascade::{MarginBoxStyle, ResolvedPageStyle, StyleTree, resolve_styles};
pub use color4::{ChannelExpr, DeferredColorMix, RelativeColor, RelativeColorSpace};
pub use container::{
    ContainerAxis, ContainerCondition, ContainerFeature, ContainerOrientation,
    ContainerQueryClause, ContainerType,
};
pub use counter_style::{
    CounterNegative, CounterPad, CounterRange, CounterStyleRegistry, CounterStyleRule,
    CounterSystem, format_predefined, is_predefined_counter_style,
};
pub use modern::{
    BorderCmykColors, BoxDecorationBreak, ClipCornerRadii, ClipFillRule, ClipPath, CmykColor,
    ColorMatrix, ColorSpec, ColumnCount, ColumnFill, ColumnSpan, ColumnWidth, FilterOp,
    FontFeatureSetting, FontVariantNumeric, FontVariationSetting, Hyphens, MixBlendMode,
    NumericFigure, NumericFraction, NumericSpacing, PageBleed, PageMarks, RawClipPath,
    RawColumnWidth, RawColumnsShorthand, RawFilterOp, RawPageBleed, RawShapeRadius, RawTextShadow,
    ShapeRadius, TextOverflow, TextShadow, compose_filter_color_matrix, compose_filter_opacity,
};
pub use parser::{
    Declaration, FontFaceRule, FontFaceSrc, MarginBoxRule, PagePseudo, PageRule, PageSelector,
    Property, StyleRule, Stylesheet, parse_inline_declarations, parse_stylesheet,
};
pub use property::{
    PropertyRegistry, PropertyRule, PropertySyntax, RegisteredProperty, SyntaxComponent,
    SyntaxMultiplier,
};
pub use selector::{
    Combinator, CompoundSelector, PseudoElement, Selector, Specificity, parse_selector_list,
};
pub use values::{
    BorderRadiusLengths, BoxLengths, ColorValue, FlexShorthand, FontSizeValue, GapLengths, Length,
    LineHeightValue, MarginBoxLengths, MarginLength, RawGridTrackBreadth, RawGridTrackEntry,
    RawGridTrackSize, SizeLength,
};
pub use visual::{
    BackgroundClip, BackgroundImage, BackgroundOrigin, BackgroundPosition, BackgroundRepeat,
    BackgroundSize, BoxShadow, GradientDirection, GradientStop, HorizontalSide, LengthOrPercent,
    ListStyleImage, ListStylePosition, ListStyleShorthand, ListStyleType, Overflow, OverflowWrap,
    RadialShape, RadialSize, RawBackgroundImage, RawBackgroundPosition, RawBackgroundShorthand,
    RawBackgroundSize, RawBoxShadow, RawGradientStop, RawRadialSize, RawTextDecoration,
    RawTextDecorationThickness, RawTransformOp, RawTransformOrigin, TextDecoration,
    TextDecorationLine, TextDecorationStyle, TextDecorationThickness, TextIndent, TransformOp,
    TransformOrigin, VerticalSide, Visibility, WhiteSpace, WordBreak, compute_transform_matrix,
    is_identity_affine, mul_affine,
};

/// Error returned when a CSS selector or value token stream cannot be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CssParseError;

/// A length resolved to PDF points (`1 pt = 1/72 inch`).
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Default)]
pub struct Pt(pub f32);

impl Pt {
    pub const ZERO: Self = Self(0.0);

    #[must_use]
    pub const fn from_px(px: f32) -> Self {
        Self(px * 0.75)
    }

    #[must_use]
    pub const fn from_mm(mm: f32) -> Self {
        Self(mm * (72.0 / 25.4))
    }

    #[must_use]
    pub const fn from_cm(cm: f32) -> Self {
        Self(cm * (72.0 / 2.54))
    }

    #[must_use]
    pub const fn from_in(inches: f32) -> Self {
        Self(inches * 72.0)
    }

    #[must_use]
    pub const fn raw(self) -> f32 {
        self.0
    }
}

/// RGBA color in sRGB space (`0..=255` per channel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const BLACK: Self = Self::rgb(0, 0, 0);
    pub const WHITE: Self = Self::rgb(255, 255, 255);
    pub const TRANSPARENT: Self = Self::rgba(0, 0, 0, 0);

    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

/// Four-sided box measurements (margins, padding, border widths).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Edges {
    pub top: Pt,
    pub right: Pt,
    pub bottom: Pt,
    pub left: Pt,
}

impl Edges {
    #[must_use]
    pub const fn uniform(value: Pt) -> Self {
        Self {
            top: value,
            right: value,
            bottom: value,
            left: value,
        }
    }

    #[must_use]
    pub const fn horizontal(self) -> Pt {
        Pt(self.left.0 + self.right.0)
    }

    #[must_use]
    pub const fn vertical(self) -> Pt {
        Pt(self.top.0 + self.bottom.0)
    }
}

/// CSS `display` mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Display {
    #[default]
    Block,
    Inline,
    InlineBlock,
    Flex,
    InlineFlex,
    Grid,
    InlineGrid,
    Table,
    TableHeaderGroup,
    TableFooterGroup,
    TableRowGroup,
    TableRow,
    TableCell,
    TableColumn,
    TableColumnGroup,
    TableCaption,
    ListItem,
    Contents,
    None,
}

/// CSS `box-sizing` model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoxSizing {
    #[default]
    ContentBox,
    BorderBox,
}

/// Four-corner border radius values (top-left, top-right, bottom-right, bottom-left).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CornerRadii {
    pub top_left: Pt,
    pub top_right: Pt,
    pub bottom_right: Pt,
    pub bottom_left: Pt,
}

impl CornerRadii {
    #[must_use]
    pub const fn uniform(radius: Pt) -> Self {
        Self {
            top_left: radius,
            top_right: radius,
            bottom_right: radius,
            bottom_left: radius,
        }
    }

    #[must_use]
    pub fn is_zero(self) -> bool {
        self.top_left.raw() <= 0.0
            && self.top_right.raw() <= 0.0
            && self.bottom_right.raw() <= 0.0
            && self.bottom_left.raw() <= 0.0
    }
}

/// CSS `flex-direction` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlexDirection {
    #[default]
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

/// CSS `flex-wrap` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlexWrap {
    #[default]
    NoWrap,
    Wrap,
    WrapReverse,
}

/// CSS `justify-content` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JustifyContent {
    #[default]
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
    Stretch,
}

/// CSS `align-items` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AlignItems {
    #[default]
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    Baseline,
}

/// CSS `align-self` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AlignSelf {
    #[default]
    Auto,
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    Baseline,
}

/// CSS `align-content` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AlignContent {
    #[default]
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

/// CSS `justify-items` property (Grid).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JustifyItems {
    #[default]
    Stretch,
    Start,
    End,
    Center,
}

/// CSS `justify-self` property (Grid).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JustifySelf {
    #[default]
    Auto,
    Start,
    End,
    Center,
    Stretch,
}

/// CSS `grid-auto-flow` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GridAutoFlow {
    #[default]
    Row,
    Column,
    RowDense,
    ColumnDense,
}

/// Resolved breadth of a single CSS Grid track (`auto`, `min-content`, `max-content`, length, `%`, `fr`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GridTrackBreadth {
    Auto,
    MinContent,
    MaxContent,
    Length(Pt),
    Percent(f32),
    Fr(f32),
}

/// Resolved CSS Grid track sizing function (single breadth or `minmax(min, max)`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GridTrackSize {
    Single(GridTrackBreadth),
    MinMax(GridTrackBreadth, GridTrackBreadth),
}

/// CSS Grid `repeat(...)` repetition count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridRepeatCount {
    Count(u16),
    AutoFill,
    AutoFit,
}

/// One entry in a resolved `grid-template-columns` / `grid-template-rows` list.
#[derive(Debug, Clone, PartialEq)]
pub enum GridTrackEntry {
    Single(GridTrackSize),
    Repeat(GridRepeatCount, Vec<GridTrackSize>),
}

/// CSS `grid-column-start` / `grid-column-end` / `grid-row-start` / `grid-row-end` placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GridLinePlacement {
    #[default]
    Auto,
    Line(i16),
    Span(u16),
}

/// One named rectangular area parsed from `grid-template-areas` (1-based grid line indices).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridTemplateArea {
    pub name: String,
    pub row_start: u16,
    pub row_end: u16,
    pub column_start: u16,
    pub column_end: u16,
}

/// Parsed CSS `grid-template-areas` matrix with explicit row/column dimensions and named areas.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GridTemplateAreas {
    pub num_rows: u16,
    pub num_columns: u16,
    pub areas: Vec<GridTemplateArea>,
}

/// Resolved SVG `fill` or `stroke` paint value from CSS stylesheets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SvgPaint {
    /// `none`
    None,
    /// `currentColor`
    CurrentColor,
    /// Solid sRGB color
    Color(Color),
    /// Paint server reference (`url(#grad)`)
    Url(String),
}

/// Bitmask flags indicating which SVG-relevant properties were declared directly on this element
/// (as opposed to inherited from an ancestor).
pub const SVG_PROP_COLOR: u8 = 1 << 0;
pub const SVG_PROP_FILL: u8 = 1 << 1;
pub const SVG_PROP_STROKE: u8 = 1 << 2;
pub const SVG_PROP_STROKE_WIDTH: u8 = 1 << 3;
pub const SVG_PROP_FILL_OPACITY: u8 = 1 << 4;
pub const SVG_PROP_STROKE_OPACITY: u8 = 1 << 5;
pub const SVG_PROP_FONT_SIZE: u8 = 1 << 6;

/// CSS `grid-area` value: either a named area identifier or explicit line placements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GridAreaValue {
    Named(String),
    Lines {
        row_start: GridLinePlacement,
        column_start: GridLinePlacement,
        row_end: GridLinePlacement,
        column_end: GridLinePlacement,
    },
}

/// CSS `object-fit` property for replaced elements (`<img>`, `<svg>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ObjectFit {
    #[default]
    Fill,
    Contain,
    Cover,
    None,
    ScaleDown,
}

/// CSS `border-collapse` model for tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BorderCollapse {
    #[default]
    Separate,
    Collapse,
}

/// CSS `table-layout` sizing algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TableLayout {
    #[default]
    Auto,
    Fixed,
}

/// CSS `vertical-align` keyword (table cells, margin boxes, and inline super/sub).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerticalAlign {
    Top,
    Middle,
    Bottom,
    #[default]
    Baseline,
    Super,
    Sub,
}

/// CSS `caption-side` placement for table `<caption>` elements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptionSide {
    #[default]
    Top,
    Bottom,
}

/// CSS `empty-cells` property for `border-collapse: separate` table cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EmptyCells {
    #[default]
    Show,
    Hide,
}

/// CSS `text-transform` keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextTransform {
    #[default]
    None,
    Uppercase,
    Lowercase,
    Capitalize,
}

/// Resolved CSS math size expression (with `em`/`rem` already folded to points;
/// only percentage references remain for layout-time evaluation).
#[derive(Debug, Clone, PartialEq)]
pub enum CalcSize {
    Linear {
        percent: f32,
        length: Pt,
    },
    Min(Vec<Self>),
    Max(Vec<Self>),
    Clamp {
        min: Box<Self>,
        val: Box<Self>,
        max: Box<Self>,
    },
}

impl CalcSize {
    /// Evaluates this size expression against the containing `reference` dimension.
    #[must_use]
    pub fn evaluate(&self, reference: Pt) -> Pt {
        match self {
            Self::Linear { percent, length } => {
                let v = (*percent / 100.0) * reference.raw() + length.raw();
                Pt(if v.is_finite() { v } else { 0.0 })
            }
            Self::Min(items) => {
                let v = items
                    .iter()
                    .map(|i| i.evaluate(reference).raw())
                    .fold(f32::INFINITY, f32::min);
                Pt(if v.is_finite() { v } else { 0.0 })
            }
            Self::Max(items) => {
                let v = items
                    .iter()
                    .map(|i| i.evaluate(reference).raw())
                    .fold(f32::NEG_INFINITY, f32::max);
                Pt(if v.is_finite() { v } else { 0.0 })
            }
            Self::Clamp { min, val, max } => {
                let lo = min.evaluate(reference).raw();
                let v = val.evaluate(reference).raw();
                let hi = max.evaluate(reference).raw();
                let res = v.min(hi).max(lo);
                Pt(if res.is_finite() { res } else { 0.0 })
            }
        }
    }

    /// Returns `true` if this expression does not depend on percentage `reference`.
    #[must_use]
    pub fn is_percent_free(&self) -> bool {
        match self {
            Self::Linear { percent, .. } => *percent == 0.0,
            Self::Min(items) | Self::Max(items) => items.iter().all(Self::is_percent_free),
            Self::Clamp { min, val, max } => {
                min.is_percent_free() && val.is_percent_free() && max.is_percent_free()
            }
        }
    }
}

/// Resolved CSS dimension (`auto`, intrinsic sizing keyword, absolute/em length in points,
/// percentage, or `calc()`/`min()`/`max()`/`clamp()`).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum SizeValue {
    #[default]
    Auto,
    MinContent,
    MaxContent,
    FitContent,
    Length(Pt),
    Percent(f32),
    Calc(Arc<CalcSize>),
}

impl SizeValue {
    /// Resolves this dimension against `reference` width, returning `None` for `auto` or intrinsic keywords.
    #[must_use]
    pub fn resolve(&self, reference: Pt) -> Option<Pt> {
        match self {
            Self::Auto | Self::MinContent | Self::MaxContent | Self::FitContent => None,
            Self::Length(pt) => Some(Pt(pt.raw().max(0.0))),
            Self::Percent(pct) => Some(Pt(((pct / 100.0) * reference.raw()).max(0.0))),
            Self::Calc(expr) => Some(Pt(expr.evaluate(reference).raw().max(0.0))),
        }
    }

    /// Returns `true` when this dimension is an intrinsic sizing keyword (`min-content`, `max-content`, `fit-content`).
    #[must_use]
    pub const fn is_intrinsic(&self) -> bool {
        matches!(self, Self::MinContent | Self::MaxContent | Self::FitContent)
    }
}

/// Resolved CSS positioning inset (`top`/`right`/`bottom`/`left`): preserves negative lengths and percentages.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum InsetValue {
    #[default]
    Auto,
    Length(Pt),
    Percent(f32),
    Calc(Arc<CalcSize>),
}

impl InsetValue {
    /// Resolves this inset against `reference` containing-block dimension, returning `None` for `auto`.
    #[must_use]
    pub fn resolve(&self, reference: Pt) -> Option<Pt> {
        match self {
            Self::Auto => None,
            Self::Length(pt) => Some(*pt),
            Self::Percent(pct) => Some(Pt((pct / 100.0) * reference.raw())),
            Self::Calc(expr) => Some(expr.evaluate(reference)),
        }
    }

    /// Returns `true` if this inset is `auto`.
    #[must_use]
    pub const fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// CSS `z-index` property (`auto` or signed integer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZIndex {
    #[default]
    Auto,
    Integer(i32),
}

/// CSS `float` property (including CSS GCPM `float: footnote`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FloatMode {
    #[default]
    None,
    Left,
    Right,
    Footnote,
}

/// CSS `clear` property (`none`, `left`, `right`, `both`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClearMode {
    #[default]
    None,
    Left,
    Right,
    Both,
}

/// CSS `font-style` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontStyle {
    #[default]
    Normal,
    Italic,
    Oblique,
}

/// CSS `direction` writing/inline directionality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    #[default]
    Ltr,
    Rtl,
}

/// CSS `unicode-bidi` algorithm override/isolation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnicodeBidi {
    #[default]
    Normal,
    Embed,
    Isolate,
    BidiOverride,
    IsolateOverride,
    Plaintext,
}

/// CSS `text-align-last` property (CSS Text Level 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlignLast {
    #[default]
    Auto,
    Start,
    End,
    Left,
    Right,
    Center,
    Justify,
}

/// CSS `text-underline-offset` property (CSS Text Decoration Level 4).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum TextUnderlineOffset {
    #[default]
    Auto,
    Length(Pt),
    Percent(f32),
}

/// CSS `tab-size` property (CSS Text Level 3).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TabSize {
    Number(f32),
    Length(Pt),
}

impl Default for TabSize {
    fn default() -> Self {
        Self::Number(8.0)
    }
}

/// CSS `text-align` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlign {
    #[default]
    Start,
    End,
    Left,
    Right,
    Center,
    Justify,
}

/// CSS `border-*-style` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BorderStyle {
    #[default]
    None,
    Hidden,
    Solid,
    Dashed,
    Dotted,
    Double,
}

/// Resolved border properties for one box edge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BorderSide {
    pub width: Pt,
    pub style: BorderStyle,
    pub color: Color,
}

impl Default for BorderSide {
    fn default() -> Self {
        Self {
            width: Pt::ZERO,
            style: BorderStyle::None,
            color: Color::BLACK,
        }
    }
}

impl BorderSide {
    /// Returns the effective border width (`0pt` when style is [`BorderStyle::None`] or [`BorderStyle::Hidden`]).
    #[must_use]
    pub const fn effective_width(self) -> Pt {
        match self.style {
            BorderStyle::None | BorderStyle::Hidden => Pt::ZERO,
            BorderStyle::Solid
            | BorderStyle::Dashed
            | BorderStyle::Dotted
            | BorderStyle::Double => self.width,
        }
    }
}

/// Resolved four-sided border properties.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Borders {
    pub top: BorderSide,
    pub right: BorderSide,
    pub bottom: BorderSide,
    pub left: BorderSide,
}

impl Borders {
    /// Returns the effective border widths for all four sides.
    #[must_use]
    pub const fn widths(self) -> Edges {
        Edges {
            top: self.top.effective_width(),
            right: self.right.effective_width(),
            bottom: self.bottom.effective_width(),
            left: self.left.effective_width(),
        }
    }
}

/// CSS Fragmentation `break-before` / `break-after` / `break-inside` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BreakRule {
    #[default]
    Auto,
    Always,
    Avoid,
    /// Force a break to the next left (even / verso) page.
    Left,
    /// Force a break to the next right (odd / recto) page.
    Right,
}

impl BreakRule {
    /// Returns `true` if this rule forces a page break (`always`, `left`, or `right`).
    #[must_use]
    pub const fn is_forced(self) -> bool {
        matches!(self, Self::Always | Self::Left | Self::Right)
    }
}

/// All 16 W3C CSS Paged Media Level 3 `@page` margin box types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarginBoxKind {
    TopLeftCorner,
    TopLeft,
    TopCenter,
    TopRight,
    TopRightCorner,
    RightTop,
    RightMiddle,
    RightBottom,
    BottomRightCorner,
    BottomRight,
    BottomCenter,
    BottomLeft,
    BottomLeftCorner,
    LeftBottom,
    LeftMiddle,
    LeftTop,
}

impl MarginBoxKind {
    /// All 16 margin boxes in clockwise W3C spec order starting from `@top-left-corner`.
    pub const ALL: [Self; 16] = [
        Self::TopLeftCorner,
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::TopRightCorner,
        Self::RightTop,
        Self::RightMiddle,
        Self::RightBottom,
        Self::BottomRightCorner,
        Self::BottomRight,
        Self::BottomCenter,
        Self::BottomLeft,
        Self::BottomLeftCorner,
        Self::LeftBottom,
        Self::LeftMiddle,
        Self::LeftTop,
    ];

    /// Parses a CSS margin at-rule name (without leading `@`, case-insensitive).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "top-left-corner" => Some(Self::TopLeftCorner),
            "top-left" => Some(Self::TopLeft),
            "top-center" => Some(Self::TopCenter),
            "top-right" => Some(Self::TopRight),
            "top-right-corner" => Some(Self::TopRightCorner),
            "right-top" => Some(Self::RightTop),
            "right-middle" => Some(Self::RightMiddle),
            "right-bottom" => Some(Self::RightBottom),
            "bottom-right-corner" => Some(Self::BottomRightCorner),
            "bottom-right" => Some(Self::BottomRight),
            "bottom-center" => Some(Self::BottomCenter),
            "bottom-left" => Some(Self::BottomLeft),
            "bottom-left-corner" => Some(Self::BottomLeftCorner),
            "left-bottom" => Some(Self::LeftBottom),
            "left-middle" => Some(Self::LeftMiddle),
            "left-top" => Some(Self::LeftTop),
            _ => None,
        }
    }

    /// Default horizontal `text-align` per CSS Paged Media Level 3 §4.2 Table 1.
    #[must_use]
    pub const fn default_text_align(self) -> TextAlign {
        match self {
            Self::TopLeft | Self::BottomLeft | Self::TopRightCorner | Self::BottomRightCorner => {
                TextAlign::Left
            }
            Self::TopRight | Self::BottomRight | Self::TopLeftCorner | Self::BottomLeftCorner => {
                TextAlign::Right
            }
            Self::TopCenter
            | Self::BottomCenter
            | Self::LeftTop
            | Self::LeftMiddle
            | Self::LeftBottom
            | Self::RightTop
            | Self::RightMiddle
            | Self::RightBottom => TextAlign::Center,
        }
    }

    /// Default `vertical-align` per CSS Paged Media Level 3 §4.2 Table 1.
    #[must_use]
    pub const fn default_vertical_align(self) -> VerticalAlign {
        match self {
            Self::LeftTop | Self::RightTop => VerticalAlign::Top,
            Self::LeftBottom | Self::RightBottom => VerticalAlign::Bottom,
            _ => VerticalAlign::Middle,
        }
    }
}

/// CSS counter formatting style used in `counter(name, style)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CounterStyle {
    #[default]
    Decimal,
    DecimalLeadingZero,
    LowerRoman,
    UpperRoman,
    LowerAlpha,
    UpperAlpha,
    LowerGreek,
    CjkDecimal,
    Hiragana,
    Katakana,
    ArabicIndic,
    Persian,
    Hebrew,
    Armenian,
    Georgian,
    Disc,
    Circle,
    Square,
    DisclosureOpen,
    DisclosureClosed,
}

impl CounterStyle {
    /// Returns the canonical CSS Counter Styles Level 3 keyword for this style.
    #[must_use]
    pub const fn as_css_name(self) -> &'static str {
        match self {
            Self::Decimal => "decimal",
            Self::DecimalLeadingZero => "decimal-leading-zero",
            Self::LowerRoman => "lower-roman",
            Self::UpperRoman => "upper-roman",
            Self::LowerAlpha => "lower-alpha",
            Self::UpperAlpha => "upper-alpha",
            Self::LowerGreek => "lower-greek",
            Self::CjkDecimal => "cjk-decimal",
            Self::Hiragana => "hiragana",
            Self::Katakana => "katakana",
            Self::ArabicIndic => "arabic-indic",
            Self::Persian => "persian",
            Self::Hebrew => "hebrew",
            Self::Armenian => "armenian",
            Self::Georgian => "georgian",
            Self::Disc => "disc",
            Self::Circle => "circle",
            Self::Square => "square",
            Self::DisclosureOpen => "disclosure-open",
            Self::DisclosureClosed => "disclosure-closed",
        }
    }

    /// Formats a counter integer according to this CSS Counter Styles Level 3 style.
    #[must_use]
    pub fn format(self, value: i32) -> String {
        counter_style::format_predefined(self.as_css_name(), value)
            .map_or_else(|| value.to_string(), |(repr, _, _)| repr)
    }
}

pub(crate) fn format_roman(value: i32, upper: bool) -> String {
    const TABLE: &[(i32, &str)] = &[
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    if !(1..=3999).contains(&value) {
        return value.to_string();
    }
    let mut rem = value;
    let mut out = String::new();
    for &(n, sym) in TABLE {
        while rem >= n {
            out.push_str(sym);
            rem -= n;
        }
    }
    if upper { out } else { out.to_ascii_lowercase() }
}

pub(crate) fn format_alpha(value: i32, upper: bool) -> String {
    if value <= 0 {
        return value.to_string();
    }
    let mut n = value as u32;
    let mut chars = Vec::new();
    let base = if upper { b'A' } else { b'a' };
    while n > 0 {
        n -= 1;
        chars.push((base + (n % 26) as u8) as char);
        n /= 26;
    }
    chars.into_iter().rev().collect()
}

/// CSS GCPM page-resolution policy for `string(name, policy)` and `element(name, policy)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StringPolicy {
    #[default]
    First,
    Start,
    Last,
    FirstExcept,
}

/// Target reference argument for CSS GCPM `target-counter()` / `target-text()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetRef {
    /// `attr(<name>)` reading the target URL/fragment from an HTML attribute (typically `href`).
    Attr(String),
    /// Literal URL or fragment string (e.g. `"#section-1"` or `url(#section-1)`).
    Url(String),
}

/// CSS GCPM `leader(<leader-type>)` fill pattern for Tables of Contents and indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaderPattern {
    Dotted,
    Solid,
    Space,
    String(String),
}

/// One component inside a CSS `content`, `string-set`, or `bookmark-label` expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentItem {
    /// Literal quoted string.
    Literal(String),
    /// `counter(<name> [, <style>])` (e.g. `counter(page)`, `counter(pages)`, `counter(footnote)`).
    Counter {
        name: String,
        style: CounterStyle,
        custom_style: Option<String>,
    },
    /// `counters(<name>, <separator> [, <style>])` joining nested counter values.
    Counters {
        name: String,
        separator: String,
        style: CounterStyle,
        custom_style: Option<String>,
    },
    /// `string(<name> [, <policy>])` reading a value assigned via `string-set`.
    StringRef { name: String, policy: StringPolicy },
    /// `element(<name> [, <policy>])` placing a `position: running(<name>)` element.
    ElementRef { name: String, policy: StringPolicy },
    /// `attr(<name>)` reading an HTML attribute from the owning element.
    Attr(String),
    /// `content()` or `content(text)` extracting the element's text content.
    ContentText,
    /// `content(first-letter)` extracting the first Unicode scalar of the element's text.
    ContentFirstLetter,
    /// `target-counter(<target>, <counter> [, <style>])` resolving a cross-reference counter (e.g. page number).
    TargetCounter {
        target: TargetRef,
        counter: String,
        style: CounterStyle,
        custom_style: Option<String>,
    },
    /// `target-counters(<target>, <counter>, <separator> [, <style>])` resolving nested cross-reference counters.
    TargetCounters {
        target: TargetRef,
        counter: String,
        separator: String,
        style: CounterStyle,
        custom_style: Option<String>,
    },
    /// `target-text(<target>)` extracting the text content of the targeted `#id` element.
    TargetText { target: TargetRef },
    /// `leader(<pattern>)` expanding across remaining line width to right-align trailing content.
    Leader(LeaderPattern),
}

/// CSS `content` property value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ContentValue {
    #[default]
    Normal,
    None,
    Items(Vec<ContentItem>),
}

/// One `<ident> <content-list>` assignment in `string-set`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringSetEntry {
    pub name: String,
    pub items: Vec<ContentItem>,
}

/// CSS `position` property (including CSS GCPM `running(<ident>)`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Position {
    #[default]
    Static,
    Relative,
    Absolute,
    Fixed,
    Running(String),
}

/// CSS GCPM `bookmark-level` property for PDF document outlines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BookmarkLevel {
    #[default]
    None,
    Level(u8),
}

/// CSS GCPM `bookmark-state` property for PDF document outlines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BookmarkState {
    #[default]
    Open,
    Closed,
}

/// CSS `text-wrap-mode` property (CSS Text Level 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextWrapMode {
    #[default]
    Wrap,
    NoWrap,
}

/// CSS `text-wrap-style` property (CSS Text Level 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextWrapStyle {
    #[default]
    Auto,
    Balance,
    Pretty,
    Stable,
}

/// CSS `color-scheme` resolved preference for `light-dark()` colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorScheme {
    #[default]
    Light,
    Dark,
}

/// Physical page dimensions from `@page { size: ... }`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageSize {
    pub width: Pt,
    pub height: Pt,
}

impl PageSize {
    /// ISO 216 A3 (`297mm x 420mm`).
    pub const A3: Self = Self {
        width: Pt::from_mm(297.0),
        height: Pt::from_mm(420.0),
    };

    /// ISO 216 A4 (`210mm x 297mm`).
    pub const A4: Self = Self {
        width: Pt::from_mm(210.0),
        height: Pt::from_mm(297.0),
    };

    /// ISO 216 A5 (`148mm x 210mm`).
    pub const A5: Self = Self {
        width: Pt::from_mm(148.0),
        height: Pt::from_mm(210.0),
    };

    /// US Letter (`8.5in x 11in`).
    pub const LETTER: Self = Self {
        width: Pt::from_in(8.5),
        height: Pt::from_in(11.0),
    };

    /// US Legal (`8.5in x 14in`).
    pub const LEGAL: Self = Self {
        width: Pt::from_in(8.5),
        height: Pt::from_in(14.0),
    };

    /// Returns a landscape orientation (width >= height) of this page size.
    #[must_use]
    pub const fn landscape(self) -> Self {
        if self.width.0 >= self.height.0 {
            self
        } else {
            Self {
                width: self.height,
                height: self.width,
            }
        }
    }

    /// Returns a portrait orientation (height >= width) of this page size.
    #[must_use]
    pub const fn portrait(self) -> Self {
        if self.height.0 >= self.width.0 {
            self
        } else {
            Self {
                width: self.height,
                height: self.width,
            }
        }
    }
}

/// Resolved `@page` rule properties.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageStyle {
    pub size: PageSize,
    pub margin: Edges,
}

impl Default for PageStyle {
    fn default() -> Self {
        Self {
            size: PageSize::A4,
            margin: Edges::uniform(Pt::from_mm(20.0)),
        }
    }
}

impl PageStyle {
    /// Printable content box width after subtracting left and right page margins.
    #[must_use]
    pub const fn content_width(self) -> Pt {
        Pt(self.size.width.0 - self.margin.horizontal().0)
    }

    /// Printable content box height after subtracting top and bottom page margins.
    #[must_use]
    pub const fn content_height(self) -> Pt {
        Pt(self.size.height.0 - self.margin.vertical().0)
    }
}

/// Compact bitflags for rare boolean properties on [`ComputedStyle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StyleFlags(u8);

impl StyleFlags {
    pub const MARGIN_TOP_AUTO: u8 = 1 << 0;
    pub const MARGIN_RIGHT_AUTO: u8 = 1 << 1;
    pub const MARGIN_BOTTOM_AUTO: u8 = 1 << 2;
    pub const MARGIN_LEFT_AUTO: u8 = 1 << 3;
    pub const DIR_AUTO: u8 = 1 << 4;

    #[must_use]
    pub const fn contains(self, mask: u8) -> bool {
        (self.0 & mask) != 0
    }

    pub const fn set(&mut self, mask: u8, value: bool) {
        if value {
            self.0 |= mask;
        } else {
            self.0 &= !mask;
        }
    }
}

/// Inherited SVG presentation properties cascaded from stylesheets onto inline `<svg>`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SvgStyle {
    pub fill: Option<SvgPaint>,
    pub stroke: Option<SvgPaint>,
    pub stroke_width: Option<Pt>,
    pub fill_opacity: Option<f32>,
    pub stroke_opacity: Option<f32>,
}

/// Inherited rare / heap-allocating properties shared across subtrees via `Arc`.
#[derive(Debug, Clone, PartialEq)]
pub struct InheritedRareStyle {
    pub lang: Option<Arc<str>>,
    pub font_feature_settings: Vec<FontFeatureSetting>,
    pub font_variation_settings: Vec<FontVariationSetting>,
    pub text_shadows: Vec<TextShadow>,
    pub text_indent: TextIndent,
    pub text_underline_offset: TextUnderlineOffset,
    pub tab_size: TabSize,
    pub list_style_type: ListStyleType,
    pub list_style_image: ListStyleImage,
    pub page: Option<String>,
    pub cmyk_color: Option<CmykColor>,
    pub svg: Option<Arc<SvgStyle>>,
}

impl Default for InheritedRareStyle {
    fn default() -> Self {
        Self {
            lang: None,
            font_feature_settings: Vec::new(),
            font_variation_settings: Vec::new(),
            text_shadows: Vec::new(),
            text_indent: TextIndent::default(),
            text_underline_offset: TextUnderlineOffset::Auto,
            tab_size: TabSize::default(),
            list_style_type: ListStyleType::Disc,
            list_style_image: ListStyleImage::None,
            page: None,
            cmyk_color: None,
            svg: None,
        }
    }
}

/// Rare box sizing constraints (`min-*`, `max-*`, `aspect-ratio`, `object-position`, `line-clamp`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SizingStyle {
    pub min_width: SizeValue,
    pub max_width: SizeValue,
    pub min_height: SizeValue,
    pub max_height: SizeValue,
    pub aspect_ratio: Option<f32>,
    pub object_position: BackgroundPosition,
    pub line_clamp: Option<u32>,
}

/// Non-color background layer properties (`background-image`, size, position, repeat, clip, origin).
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundStyle {
    pub images: Vec<BackgroundImage>,
    pub size: BackgroundSize,
    pub position: BackgroundPosition,
    pub repeat: BackgroundRepeat,
    pub clip: BackgroundClip,
    pub origin: BackgroundOrigin,
}

impl Default for BackgroundStyle {
    fn default() -> Self {
        Self {
            images: Vec::new(),
            size: BackgroundSize::Auto,
            position: BackgroundPosition::default(),
            repeat: BackgroundRepeat::Repeat,
            clip: BackgroundClip::BorderBox,
            origin: BackgroundOrigin::PaddingBox,
        }
    }
}

/// Visual effects (`box-shadow`, 2D transforms, `filter`, `clip-path`, `outline`, `mix-blend-mode`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EffectsStyle {
    pub box_shadows: Vec<BoxShadow>,
    pub transform: Vec<TransformOp>,
    pub transform_origin: TransformOrigin,
    pub translate: Option<(LengthOrPercent, LengthOrPercent)>,
    pub rotate: Option<f32>,
    pub scale: Option<(f32, f32)>,
    pub filters: Vec<FilterOp>,
    pub clip_path: ClipPath,
    pub outline: BorderSide,
    pub outline_offset: Pt,
    pub mix_blend_mode: MixBlendMode,
}

/// CSS positioning & inset offsets (`position`, `top`/`right`/`bottom`/`left`, `z-index`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PositionStyle {
    pub position: Position,
    pub top: InsetValue,
    pub right: InsetValue,
    pub bottom: InsetValue,
    pub left: InsetValue,
    pub z_index: ZIndex,
}

/// CSS Flexbox & Box Alignment properties (`flex-*`, `justify-*`, `align-*`, `gap`, `order`).
#[derive(Debug, Clone, PartialEq)]
pub struct FlexStyle {
    pub direction: FlexDirection,
    pub wrap: FlexWrap,
    pub grow: f32,
    pub shrink: f32,
    pub basis: SizeValue,
    pub justify_content: JustifyContent,
    pub align_items: AlignItems,
    pub align_self: AlignSelf,
    pub align_content: AlignContent,
    pub justify_items: JustifyItems,
    pub justify_self: JustifySelf,
    pub row_gap: SizeValue,
    pub column_gap: SizeValue,
    pub order: i32,
}

impl Default for FlexStyle {
    fn default() -> Self {
        Self {
            direction: FlexDirection::Row,
            wrap: FlexWrap::NoWrap,
            grow: 0.0,
            shrink: 1.0,
            basis: SizeValue::Auto,
            justify_content: JustifyContent::FlexStart,
            align_items: AlignItems::Stretch,
            align_self: AlignSelf::Auto,
            align_content: AlignContent::Stretch,
            justify_items: JustifyItems::Stretch,
            justify_self: JustifySelf::Auto,
            row_gap: SizeValue::Length(Pt::ZERO),
            column_gap: SizeValue::Length(Pt::ZERO),
            order: 0,
        }
    }
}

/// CSS Grid template, auto-track, placement, and named-area properties.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GridStyle {
    pub template_columns: Vec<GridTrackEntry>,
    pub template_rows: Vec<GridTrackEntry>,
    pub auto_columns: Vec<GridTrackSize>,
    pub auto_rows: Vec<GridTrackSize>,
    pub auto_flow: GridAutoFlow,
    pub column_start: GridLinePlacement,
    pub column_end: GridLinePlacement,
    pub row_start: GridLinePlacement,
    pub row_end: GridLinePlacement,
    pub template_areas: GridTemplateAreas,
    pub area: Option<String>,
}

/// CSS Multi-Column Layout properties.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MulticolStyle {
    pub column_count: ColumnCount,
    pub column_width: ColumnWidth,
    pub column_rule: BorderSide,
    pub column_span: ColumnSpan,
    pub column_fill: ColumnFill,
}

/// Non-inherited exact `DeviceCMYK` color overrides for backgrounds, borders, outlines, and column rules.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CmykStyle {
    pub background_color: Option<CmykColor>,
    pub border_colors: BorderCmykColors,
    pub outline_color: Option<CmykColor>,
    pub column_rule_color: Option<CmykColor>,
}

/// Paged Media / GCPM / Container Query properties (`string-set`, `content`, `bookmark-*`, `counter-*`, `container-*`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PagedStyle {
    pub string_set: Vec<StringSetEntry>,
    pub content: ContentValue,
    pub bookmark_level: BookmarkLevel,
    pub bookmark_label: Option<Vec<ContentItem>>,
    pub bookmark_state: BookmarkState,
    pub counter_reset: Vec<(String, i32)>,
    pub counter_increment: Vec<(String, i32)>,
    pub container_type: ContainerType,
    pub container_name: Vec<String>,
}

static DEFAULT_SIZE_AUTO: SizeValue = SizeValue::Auto;
static DEFAULT_SIZE_ZERO: SizeValue = SizeValue::Length(Pt::ZERO);
static DEFAULT_INSET_AUTO: InsetValue = InsetValue::Auto;
static DEFAULT_POSITION_STATIC: Position = Position::Static;
static DEFAULT_CLIP_PATH_NONE: ClipPath = ClipPath::None;
static DEFAULT_TEXT_INDENT: TextIndent = TextIndent::Length(Pt::ZERO);
static DEFAULT_LIST_STYLE_TYPE: ListStyleType = ListStyleType::Disc;
static DEFAULT_LIST_STYLE_IMAGE: ListStyleImage = ListStyleImage::None;
static DEFAULT_CONTENT_NORMAL: ContentValue = ContentValue::Normal;
static DEFAULT_GRID_TEMPLATE_AREAS: GridTemplateAreas = GridTemplateAreas {
    num_rows: 0,
    num_columns: 0,
    areas: Vec::new(),
};

/// Computed CSS `line-height`, preserving unitless multiplier vs fixed length inheritance
/// per CSS Inline Layout Level 3.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineHeight {
    /// Unitless multiplier (inherited as a multiplier and recomputed per descendant `font-size`).
    Number(f32),
    /// Resolved absolute length in points (inherited unchanged to descendants).
    Length(Pt),
}

impl LineHeight {
    /// Resolves this `line-height` to a non-negative finite point length against `font_size`.
    #[must_use]
    pub fn resolved_pt(self, font_size: Pt) -> Pt {
        let raw = match self {
            Self::Number(n) => font_size.raw() * n,
            Self::Length(pt) => pt.raw(),
        };
        Pt(if raw.is_finite() { raw.max(0.0) } else { 0.0 })
    }

    /// Compares two `LineHeight` values bitwise (variant and IEEE-754 bit pattern).
    #[must_use]
    pub const fn eq_bits(self, other: Self) -> bool {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.to_bits() == b.to_bits(),
            (Self::Length(a), Self::Length(b)) => a.raw().to_bits() == b.raw().to_bits(),
            _ => false,
        }
    }
}

impl Default for LineHeight {
    fn default() -> Self {
        Self::Number(1.4)
    }
}

/// Resolved CSS properties for a single DOM node.
///
/// Hot box-model and typography fields live inline; rare/domain-specific property groups
/// (`sizing`, `background`, `effects`, `positioning`, `flex`, `grid`, `multicol`, `cmyk`,
/// `paged`) are boxed on demand, and rare inherited properties (`inherited_rare`) are
/// shared across subtrees via `Arc`.
#[derive(Debug, Clone, PartialEq)]
pub struct ComputedStyle {
    pub display: Display,
    pub box_sizing: BoxSizing,
    pub width: SizeValue,
    pub height: SizeValue,
    pub color: Color,
    pub background_color: Color,
    pub opacity: f32,
    pub visibility: Visibility,
    pub overflow_x: Overflow,
    pub overflow_y: Overflow,
    pub font_family: Arc<[String]>,
    pub font_size: Pt,
    pub font_weight: u16,
    pub font_style: FontStyle,
    pub line_height: LineHeight,
    pub letter_spacing: Pt,
    pub word_spacing: Pt,
    pub direction: Direction,
    pub unicode_bidi: UnicodeBidi,
    pub text_align: TextAlign,
    pub text_align_last: TextAlignLast,
    pub text_transform: TextTransform,
    pub text_decoration: TextDecoration,
    pub white_space: WhiteSpace,
    pub text_wrap_mode: TextWrapMode,
    pub text_wrap_style: TextWrapStyle,
    pub overflow_wrap: OverflowWrap,
    pub word_break: WordBreak,
    pub list_style_position: ListStylePosition,
    pub vertical_align: VerticalAlign,
    pub margin: Edges,
    pub padding: Edges,
    pub borders: Borders,
    pub border_radius: CornerRadii,
    pub border_collapse: BorderCollapse,
    pub border_spacing: (Pt, Pt),
    pub table_layout: TableLayout,
    pub caption_side: CaptionSide,
    pub empty_cells: EmptyCells,
    pub object_fit: ObjectFit,
    pub float_mode: FloatMode,
    pub clear: ClearMode,
    pub break_before: BreakRule,
    pub break_after: BreakRule,
    pub break_inside: BreakRule,
    pub orphans: u16,
    pub widows: u16,
    pub hyphens: Hyphens,
    pub font_variant_numeric: FontVariantNumeric,
    pub box_decoration_break: BoxDecorationBreak,
    pub text_overflow: TextOverflow,
    pub color_scheme: ColorScheme,
    pub svg_direct_props: u8,
    pub flags: StyleFlags,
    // Boxed / Arc-shared rare & domain-specific property groups:
    pub inherited_rare: Option<Arc<InheritedRareStyle>>,
    pub sizing: Option<Box<SizingStyle>>,
    pub background: Option<Box<BackgroundStyle>>,
    pub effects: Option<Box<EffectsStyle>>,
    pub positioning: Option<Box<PositionStyle>>,
    pub flex: Option<Box<FlexStyle>>,
    pub grid: Option<Box<GridStyle>>,
    pub multicol: Option<Box<MulticolStyle>>,
    pub cmyk: Option<Box<CmykStyle>>,
    pub paged: Option<Box<PagedStyle>>,
}

impl ComputedStyle {
    /// Resolves the element's `line-height` to a non-negative finite point length.
    #[must_use]
    pub fn resolved_line_height(&self) -> Pt {
        self.line_height.resolved_pt(self.font_size)
    }

    // --- Packed boolean flags ---

    #[must_use]
    pub const fn margin_top_auto(&self) -> bool {
        self.flags.contains(StyleFlags::MARGIN_TOP_AUTO)
    }

    pub const fn set_margin_top_auto(&mut self, value: bool) {
        self.flags.set(StyleFlags::MARGIN_TOP_AUTO, value);
    }

    #[must_use]
    pub const fn margin_right_auto(&self) -> bool {
        self.flags.contains(StyleFlags::MARGIN_RIGHT_AUTO)
    }

    pub const fn set_margin_right_auto(&mut self, value: bool) {
        self.flags.set(StyleFlags::MARGIN_RIGHT_AUTO, value);
    }

    #[must_use]
    pub const fn margin_bottom_auto(&self) -> bool {
        self.flags.contains(StyleFlags::MARGIN_BOTTOM_AUTO)
    }

    pub const fn set_margin_bottom_auto(&mut self, value: bool) {
        self.flags.set(StyleFlags::MARGIN_BOTTOM_AUTO, value);
    }

    #[must_use]
    pub const fn margin_left_auto(&self) -> bool {
        self.flags.contains(StyleFlags::MARGIN_LEFT_AUTO)
    }

    pub const fn set_margin_left_auto(&mut self, value: bool) {
        self.flags.set(StyleFlags::MARGIN_LEFT_AUTO, value);
    }

    #[must_use]
    pub const fn dir_auto(&self) -> bool {
        self.flags.contains(StyleFlags::DIR_AUTO)
    }

    pub const fn set_dir_auto(&mut self, value: bool) {
        self.flags.set(StyleFlags::DIR_AUTO, value);
    }

    // --- Inherited rare style accessors ---

    pub fn inherited_rare_mut(&mut self) -> &mut InheritedRareStyle {
        Arc::make_mut(
            self.inherited_rare
                .get_or_insert_with(|| Arc::new(InheritedRareStyle::default())),
        )
    }

    pub fn svg_mut(&mut self) -> &mut SvgStyle {
        Arc::make_mut(
            self.inherited_rare_mut()
                .svg
                .get_or_insert_with(|| Arc::new(SvgStyle::default())),
        )
    }

    #[must_use]
    pub fn lang(&self) -> Option<&str> {
        self.inherited_rare
            .as_deref()
            .and_then(|r| r.lang.as_deref())
    }

    #[must_use]
    pub fn lang_arc(&self) -> Option<Arc<str>> {
        self.inherited_rare
            .as_deref()
            .and_then(|r| r.lang.as_ref().map(Arc::clone))
    }

    #[must_use]
    pub fn font_feature_settings(&self) -> &[FontFeatureSetting] {
        self.inherited_rare
            .as_deref()
            .map_or(&[], |r| r.font_feature_settings.as_slice())
    }

    #[must_use]
    pub fn font_variation_settings(&self) -> &[FontVariationSetting] {
        self.inherited_rare
            .as_deref()
            .map_or(&[], |r| r.font_variation_settings.as_slice())
    }

    #[must_use]
    pub fn text_shadows(&self) -> &[TextShadow] {
        self.inherited_rare
            .as_deref()
            .map_or(&[], |r| r.text_shadows.as_slice())
    }

    #[must_use]
    pub fn text_indent(&self) -> &TextIndent {
        self.inherited_rare
            .as_deref()
            .map_or(&DEFAULT_TEXT_INDENT, |r| &r.text_indent)
    }

    #[must_use]
    pub fn text_underline_offset(&self) -> TextUnderlineOffset {
        self.inherited_rare
            .as_deref()
            .map_or(TextUnderlineOffset::Auto, |r| r.text_underline_offset)
    }

    #[must_use]
    pub fn tab_size(&self) -> TabSize {
        self.inherited_rare
            .as_deref()
            .map_or_else(TabSize::default, |r| r.tab_size)
    }

    #[must_use]
    pub fn list_style_type(&self) -> &ListStyleType {
        self.inherited_rare
            .as_deref()
            .map_or(&DEFAULT_LIST_STYLE_TYPE, |r| &r.list_style_type)
    }

    #[must_use]
    pub fn list_style_image(&self) -> &ListStyleImage {
        self.inherited_rare
            .as_deref()
            .map_or(&DEFAULT_LIST_STYLE_IMAGE, |r| &r.list_style_image)
    }

    #[must_use]
    pub fn page(&self) -> Option<&str> {
        self.inherited_rare
            .as_deref()
            .and_then(|r| r.page.as_deref())
    }

    #[must_use]
    pub fn cmyk_color(&self) -> Option<CmykColor> {
        self.inherited_rare.as_deref().and_then(|r| r.cmyk_color)
    }

    #[must_use]
    pub fn svg(&self) -> Option<&SvgStyle> {
        self.inherited_rare
            .as_deref()
            .and_then(|r| r.svg.as_deref())
    }

    #[must_use]
    pub fn svg_fill(&self) -> Option<&SvgPaint> {
        self.svg().and_then(|s| s.fill.as_ref())
    }

    #[must_use]
    pub fn svg_stroke(&self) -> Option<&SvgPaint> {
        self.svg().and_then(|s| s.stroke.as_ref())
    }

    #[must_use]
    pub fn svg_stroke_width(&self) -> Option<Pt> {
        self.svg().and_then(|s| s.stroke_width)
    }

    #[must_use]
    pub fn svg_fill_opacity(&self) -> Option<f32> {
        self.svg().and_then(|s| s.fill_opacity)
    }

    #[must_use]
    pub fn svg_stroke_opacity(&self) -> Option<f32> {
        self.svg().and_then(|s| s.stroke_opacity)
    }

    // --- Sizing extras accessors ---

    pub fn sizing_mut(&mut self) -> &mut SizingStyle {
        self.sizing.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn min_width(&self) -> &SizeValue {
        self.sizing
            .as_deref()
            .map_or(&DEFAULT_SIZE_AUTO, |s| &s.min_width)
    }

    #[must_use]
    pub fn max_width(&self) -> &SizeValue {
        self.sizing
            .as_deref()
            .map_or(&DEFAULT_SIZE_AUTO, |s| &s.max_width)
    }

    #[must_use]
    pub fn min_height(&self) -> &SizeValue {
        self.sizing
            .as_deref()
            .map_or(&DEFAULT_SIZE_AUTO, |s| &s.min_height)
    }

    #[must_use]
    pub fn max_height(&self) -> &SizeValue {
        self.sizing
            .as_deref()
            .map_or(&DEFAULT_SIZE_AUTO, |s| &s.max_height)
    }

    #[must_use]
    pub fn aspect_ratio(&self) -> Option<f32> {
        self.sizing.as_deref().and_then(|s| s.aspect_ratio)
    }

    #[must_use]
    pub fn object_position(&self) -> BackgroundPosition {
        self.sizing
            .as_deref()
            .map_or_else(BackgroundPosition::default, |s| s.object_position)
    }

    #[must_use]
    pub fn line_clamp(&self) -> Option<u32> {
        self.sizing.as_deref().and_then(|s| s.line_clamp)
    }

    // --- Background style accessors ---

    pub fn background_mut(&mut self) -> &mut BackgroundStyle {
        self.background.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn background_images(&self) -> &[BackgroundImage] {
        self.background
            .as_deref()
            .map_or(&[], |b| b.images.as_slice())
    }

    #[must_use]
    pub fn background_size(&self) -> BackgroundSize {
        self.background
            .as_deref()
            .map_or(BackgroundSize::Auto, |b| b.size)
    }

    #[must_use]
    pub fn background_position(&self) -> BackgroundPosition {
        self.background
            .as_deref()
            .map_or_else(BackgroundPosition::default, |b| b.position)
    }

    #[must_use]
    pub fn background_repeat(&self) -> BackgroundRepeat {
        self.background
            .as_deref()
            .map_or(BackgroundRepeat::Repeat, |b| b.repeat)
    }

    #[must_use]
    pub fn background_clip(&self) -> BackgroundClip {
        self.background
            .as_deref()
            .map_or(BackgroundClip::BorderBox, |b| b.clip)
    }

    #[must_use]
    pub fn background_origin(&self) -> BackgroundOrigin {
        self.background
            .as_deref()
            .map_or(BackgroundOrigin::PaddingBox, |b| b.origin)
    }

    // --- Effects style accessors ---

    pub fn effects_mut(&mut self) -> &mut EffectsStyle {
        self.effects.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn box_shadows(&self) -> &[BoxShadow] {
        self.effects
            .as_deref()
            .map_or(&[], |e| e.box_shadows.as_slice())
    }

    #[must_use]
    pub fn transform(&self) -> &[TransformOp] {
        self.effects
            .as_deref()
            .map_or(&[], |e| e.transform.as_slice())
    }

    #[must_use]
    pub fn transform_origin(&self) -> TransformOrigin {
        self.effects
            .as_deref()
            .map_or_else(TransformOrigin::default, |e| e.transform_origin)
    }

    #[must_use]
    pub fn translate(&self) -> Option<(LengthOrPercent, LengthOrPercent)> {
        self.effects.as_deref().and_then(|e| e.translate)
    }

    #[must_use]
    pub fn rotate(&self) -> Option<f32> {
        self.effects.as_deref().and_then(|e| e.rotate)
    }

    #[must_use]
    pub fn scale(&self) -> Option<(f32, f32)> {
        self.effects.as_deref().and_then(|e| e.scale)
    }

    #[must_use]
    pub fn filters(&self) -> &[FilterOp] {
        self.effects
            .as_deref()
            .map_or(&[], |e| e.filters.as_slice())
    }

    #[must_use]
    pub fn clip_path(&self) -> &ClipPath {
        self.effects
            .as_deref()
            .map_or(&DEFAULT_CLIP_PATH_NONE, |e| &e.clip_path)
    }

    #[must_use]
    pub fn outline(&self) -> BorderSide {
        self.effects
            .as_deref()
            .map_or_else(BorderSide::default, |e| e.outline)
    }

    #[must_use]
    pub fn outline_offset(&self) -> Pt {
        self.effects
            .as_deref()
            .map_or(Pt::ZERO, |e| e.outline_offset)
    }

    #[must_use]
    pub fn mix_blend_mode(&self) -> MixBlendMode {
        self.effects
            .as_deref()
            .map_or(MixBlendMode::Normal, |e| e.mix_blend_mode)
    }

    // --- Positioning style accessors ---

    pub fn positioning_mut(&mut self) -> &mut PositionStyle {
        self.positioning.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn position(&self) -> &Position {
        self.positioning
            .as_deref()
            .map_or(&DEFAULT_POSITION_STATIC, |p| &p.position)
    }

    #[must_use]
    pub fn top(&self) -> &InsetValue {
        self.positioning
            .as_deref()
            .map_or(&DEFAULT_INSET_AUTO, |p| &p.top)
    }

    #[must_use]
    pub fn right(&self) -> &InsetValue {
        self.positioning
            .as_deref()
            .map_or(&DEFAULT_INSET_AUTO, |p| &p.right)
    }

    #[must_use]
    pub fn bottom(&self) -> &InsetValue {
        self.positioning
            .as_deref()
            .map_or(&DEFAULT_INSET_AUTO, |p| &p.bottom)
    }

    #[must_use]
    pub fn left(&self) -> &InsetValue {
        self.positioning
            .as_deref()
            .map_or(&DEFAULT_INSET_AUTO, |p| &p.left)
    }

    #[must_use]
    pub fn z_index(&self) -> ZIndex {
        self.positioning
            .as_deref()
            .map_or(ZIndex::Auto, |p| p.z_index)
    }

    // --- Flex & alignment style accessors ---

    pub fn flex_mut(&mut self) -> &mut FlexStyle {
        self.flex.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn flex_direction(&self) -> FlexDirection {
        self.flex
            .as_deref()
            .map_or(FlexDirection::Row, |f| f.direction)
    }

    #[must_use]
    pub fn flex_wrap(&self) -> FlexWrap {
        self.flex.as_deref().map_or(FlexWrap::NoWrap, |f| f.wrap)
    }

    #[must_use]
    pub fn flex_grow(&self) -> f32 {
        self.flex.as_deref().map_or(0.0, |f| f.grow)
    }

    #[must_use]
    pub fn flex_shrink(&self) -> f32 {
        self.flex.as_deref().map_or(1.0, |f| f.shrink)
    }

    #[must_use]
    pub fn flex_basis(&self) -> &SizeValue {
        self.flex
            .as_deref()
            .map_or(&DEFAULT_SIZE_AUTO, |f| &f.basis)
    }

    #[must_use]
    pub fn justify_content(&self) -> JustifyContent {
        self.flex
            .as_deref()
            .map_or(JustifyContent::FlexStart, |f| f.justify_content)
    }

    #[must_use]
    pub fn align_items(&self) -> AlignItems {
        self.flex
            .as_deref()
            .map_or(AlignItems::Stretch, |f| f.align_items)
    }

    #[must_use]
    pub fn align_self(&self) -> AlignSelf {
        self.flex
            .as_deref()
            .map_or(AlignSelf::Auto, |f| f.align_self)
    }

    #[must_use]
    pub fn align_content(&self) -> AlignContent {
        self.flex
            .as_deref()
            .map_or(AlignContent::Stretch, |f| f.align_content)
    }

    #[must_use]
    pub fn justify_items(&self) -> JustifyItems {
        self.flex
            .as_deref()
            .map_or(JustifyItems::Stretch, |f| f.justify_items)
    }

    #[must_use]
    pub fn justify_self(&self) -> JustifySelf {
        self.flex
            .as_deref()
            .map_or(JustifySelf::Auto, |f| f.justify_self)
    }

    #[must_use]
    pub fn row_gap(&self) -> &SizeValue {
        self.flex
            .as_deref()
            .map_or(&DEFAULT_SIZE_ZERO, |f| &f.row_gap)
    }

    #[must_use]
    pub fn column_gap(&self) -> &SizeValue {
        self.flex
            .as_deref()
            .map_or(&DEFAULT_SIZE_ZERO, |f| &f.column_gap)
    }

    #[must_use]
    pub fn order(&self) -> i32 {
        self.flex.as_deref().map_or(0, |f| f.order)
    }

    // --- Grid style accessors ---

    pub fn grid_mut(&mut self) -> &mut GridStyle {
        self.grid.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn grid_template_columns(&self) -> &[GridTrackEntry] {
        self.grid
            .as_deref()
            .map_or(&[], |g| g.template_columns.as_slice())
    }

    #[must_use]
    pub fn grid_template_rows(&self) -> &[GridTrackEntry] {
        self.grid
            .as_deref()
            .map_or(&[], |g| g.template_rows.as_slice())
    }

    #[must_use]
    pub fn grid_auto_columns(&self) -> &[GridTrackSize] {
        self.grid
            .as_deref()
            .map_or(&[], |g| g.auto_columns.as_slice())
    }

    #[must_use]
    pub fn grid_auto_rows(&self) -> &[GridTrackSize] {
        self.grid.as_deref().map_or(&[], |g| g.auto_rows.as_slice())
    }

    #[must_use]
    pub fn grid_auto_flow(&self) -> GridAutoFlow {
        self.grid
            .as_deref()
            .map_or(GridAutoFlow::Row, |g| g.auto_flow)
    }

    #[must_use]
    pub fn grid_column_start(&self) -> GridLinePlacement {
        self.grid
            .as_deref()
            .map_or(GridLinePlacement::Auto, |g| g.column_start)
    }

    #[must_use]
    pub fn grid_column_end(&self) -> GridLinePlacement {
        self.grid
            .as_deref()
            .map_or(GridLinePlacement::Auto, |g| g.column_end)
    }

    #[must_use]
    pub fn grid_row_start(&self) -> GridLinePlacement {
        self.grid
            .as_deref()
            .map_or(GridLinePlacement::Auto, |g| g.row_start)
    }

    #[must_use]
    pub fn grid_row_end(&self) -> GridLinePlacement {
        self.grid
            .as_deref()
            .map_or(GridLinePlacement::Auto, |g| g.row_end)
    }

    #[must_use]
    pub fn grid_template_areas(&self) -> &GridTemplateAreas {
        self.grid
            .as_deref()
            .map_or(&DEFAULT_GRID_TEMPLATE_AREAS, |g| &g.template_areas)
    }

    #[must_use]
    pub fn grid_area(&self) -> Option<&str> {
        self.grid.as_deref().and_then(|g| g.area.as_deref())
    }

    // --- Multicol style accessors ---

    pub fn multicol_mut(&mut self) -> &mut MulticolStyle {
        self.multicol.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn column_count(&self) -> ColumnCount {
        self.multicol
            .as_deref()
            .map_or(ColumnCount::Auto, |m| m.column_count)
    }

    #[must_use]
    pub fn column_width(&self) -> ColumnWidth {
        self.multicol
            .as_deref()
            .map_or(ColumnWidth::Auto, |m| m.column_width)
    }

    #[must_use]
    pub fn column_rule(&self) -> BorderSide {
        self.multicol
            .as_deref()
            .map_or_else(BorderSide::default, |m| m.column_rule)
    }

    #[must_use]
    pub fn column_span(&self) -> ColumnSpan {
        self.multicol
            .as_deref()
            .map_or(ColumnSpan::None, |m| m.column_span)
    }

    #[must_use]
    pub fn column_fill(&self) -> ColumnFill {
        self.multicol
            .as_deref()
            .map_or(ColumnFill::Balance, |m| m.column_fill)
    }

    // --- CMYK style accessors ---

    pub fn cmyk_mut(&mut self) -> &mut CmykStyle {
        self.cmyk.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn cmyk_background_color(&self) -> Option<CmykColor> {
        self.cmyk.as_deref().and_then(|c| c.background_color)
    }

    #[must_use]
    pub fn cmyk_border_colors(&self) -> BorderCmykColors {
        self.cmyk
            .as_deref()
            .map_or_else(BorderCmykColors::default, |c| c.border_colors)
    }

    #[must_use]
    pub fn cmyk_outline_color(&self) -> Option<CmykColor> {
        self.cmyk.as_deref().and_then(|c| c.outline_color)
    }

    #[must_use]
    pub fn cmyk_column_rule_color(&self) -> Option<CmykColor> {
        self.cmyk.as_deref().and_then(|c| c.column_rule_color)
    }

    // --- Paged / GCPM / Container style accessors ---

    pub fn paged_mut(&mut self) -> &mut PagedStyle {
        self.paged.get_or_insert_with(Box::default)
    }

    #[must_use]
    pub fn string_set(&self) -> &[StringSetEntry] {
        self.paged
            .as_deref()
            .map_or(&[], |p| p.string_set.as_slice())
    }

    #[must_use]
    pub fn content(&self) -> &ContentValue {
        self.paged
            .as_deref()
            .map_or(&DEFAULT_CONTENT_NORMAL, |p| &p.content)
    }

    #[must_use]
    pub fn bookmark_level(&self) -> BookmarkLevel {
        self.paged
            .as_deref()
            .map_or(BookmarkLevel::None, |p| p.bookmark_level)
    }

    #[must_use]
    pub fn bookmark_label(&self) -> Option<&[ContentItem]> {
        self.paged
            .as_deref()
            .and_then(|p| p.bookmark_label.as_deref())
    }

    #[must_use]
    pub fn bookmark_state(&self) -> BookmarkState {
        self.paged
            .as_deref()
            .map_or(BookmarkState::Open, |p| p.bookmark_state)
    }

    #[must_use]
    pub fn counter_reset(&self) -> &[(String, i32)] {
        self.paged
            .as_deref()
            .map_or(&[], |p| p.counter_reset.as_slice())
    }

    #[must_use]
    pub fn counter_increment(&self) -> &[(String, i32)] {
        self.paged
            .as_deref()
            .map_or(&[], |p| p.counter_increment.as_slice())
    }

    #[must_use]
    pub fn container_type(&self) -> ContainerType {
        self.paged
            .as_deref()
            .map_or(ContainerType::Normal, |p| p.container_type)
    }

    #[must_use]
    pub fn container_name(&self) -> &[String] {
        self.paged
            .as_deref()
            .map_or(&[], |p| p.container_name.as_slice())
    }

    // --- Transform composition helpers ---

    /// Returns `true` if this element has any transform (`translate`, `rotate`, `scale`, or `transform`).
    #[must_use]
    pub fn has_transform(&self) -> bool {
        self.effects.as_deref().is_some_and(|e| {
            e.translate.is_some()
                || e.rotate.is_some()
                || e.scale.is_some()
                || !e.transform.is_empty()
        })
    }

    /// Returns the combined transform operation list in exact CSS Transforms Level 2 §3 order:
    /// `translate` -> `rotate` -> `scale` -> `transform`.
    #[must_use]
    pub fn effective_transform_ops(&self) -> Vec<TransformOp> {
        let Some(e) = self.effects.as_deref() else {
            return Vec::new();
        };
        if e.translate.is_none() && e.rotate.is_none() && e.scale.is_none() {
            return e.transform.clone();
        }
        let mut ops = Vec::with_capacity(e.transform.len() + 3);
        if let Some((tx, ty)) = e.translate {
            ops.push(TransformOp::Translate(tx, ty));
        }
        if let Some(rad) = e.rotate {
            ops.push(TransformOp::Rotate(rad));
        }
        if let Some((sx, sy)) = e.scale {
            ops.push(TransformOp::Scale(sx, sy));
        }
        ops.extend_from_slice(&e.transform);
        ops
    }

    /// Computes the effective 2D affine transform matrix around `transform-origin` in exact
    /// CSS Transforms Level 2 §3 composition order: `translate` -> `rotate` -> `scale` -> `transform`.
    #[must_use]
    pub fn effective_transform_matrix(
        &self,
        box_x: f32,
        box_y: f32,
        box_w: f32,
        box_h: f32,
    ) -> [f32; 6] {
        let Some(e) = self.effects.as_deref() else {
            return [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        };
        if e.translate.is_none() && e.rotate.is_none() && e.scale.is_none() {
            return compute_transform_matrix(
                &e.transform,
                e.transform_origin,
                box_x,
                box_y,
                box_w,
                box_h,
            );
        }
        let mut ops = Vec::with_capacity(e.transform.len() + 3);
        if let Some((tx, ty)) = e.translate {
            ops.push(TransformOp::Translate(tx, ty));
        }
        if let Some(rad) = e.rotate {
            ops.push(TransformOp::Rotate(rad));
        }
        if let Some((sx, sy)) = e.scale {
            ops.push(TransformOp::Scale(sx, sy));
        }
        ops.extend_from_slice(&e.transform);
        compute_transform_matrix(&ops, e.transform_origin, box_x, box_y, box_w, box_h)
    }
}

impl Default for ComputedStyle {
    fn default() -> Self {
        Self {
            display: Display::Block,
            box_sizing: BoxSizing::ContentBox,
            width: SizeValue::Auto,
            height: SizeValue::Auto,
            color: Color::BLACK,
            background_color: Color::TRANSPARENT,
            opacity: 1.0,
            visibility: Visibility::Visible,
            overflow_x: Overflow::Visible,
            overflow_y: Overflow::Visible,
            font_family: default_font_family(),
            font_size: Pt(12.0),
            font_weight: 400,
            font_style: FontStyle::Normal,
            line_height: LineHeight::Number(1.4),
            letter_spacing: Pt::ZERO,
            word_spacing: Pt::ZERO,
            direction: Direction::Ltr,
            unicode_bidi: UnicodeBidi::Normal,
            text_align: TextAlign::Start,
            text_align_last: TextAlignLast::Auto,
            text_transform: TextTransform::None,
            text_decoration: TextDecoration::default(),
            white_space: WhiteSpace::Normal,
            text_wrap_mode: TextWrapMode::Wrap,
            text_wrap_style: TextWrapStyle::Auto,
            overflow_wrap: OverflowWrap::Normal,
            word_break: WordBreak::Normal,
            list_style_position: ListStylePosition::Outside,
            vertical_align: VerticalAlign::Baseline,
            margin: Edges::default(),
            padding: Edges::default(),
            borders: Borders::default(),
            border_radius: CornerRadii::default(),
            border_collapse: BorderCollapse::Separate,
            border_spacing: (Pt::ZERO, Pt::ZERO),
            table_layout: TableLayout::Auto,
            caption_side: CaptionSide::Top,
            empty_cells: EmptyCells::Show,
            object_fit: ObjectFit::Fill,
            float_mode: FloatMode::None,
            clear: ClearMode::None,
            break_before: BreakRule::Auto,
            break_after: BreakRule::Auto,
            break_inside: BreakRule::Auto,
            orphans: 2,
            widows: 2,
            hyphens: Hyphens::Manual,
            font_variant_numeric: FontVariantNumeric::NORMAL,
            box_decoration_break: BoxDecorationBreak::Slice,
            text_overflow: TextOverflow::Clip,
            color_scheme: ColorScheme::Light,
            svg_direct_props: 0,
            flags: StyleFlags::default(),
            inherited_rare: None,
            sizing: None,
            background: None,
            effects: None,
            positioning: None,
            flex: None,
            grid: None,
            multicol: None,
            cmyk: None,
            paged: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_conversions_match_css_spec() {
        assert!((Pt::from_px(96.0).raw() - 72.0).abs() < 1e-4);
        assert!((Pt::from_in(1.0).raw() - 72.0).abs() < 1e-4);
        assert!((PageSize::A4.width.raw() - 595.2756).abs() < 0.01);
        assert!((PageSize::A4.height.raw() - 841.8898).abs() < 0.01);
        assert_eq!(PageSize::A4.landscape().width, PageSize::A4.height);
        assert_eq!(PageSize::A4.landscape().height, PageSize::A4.width);
    }

    #[test]
    fn computed_style_size_budget() {
        let size = std::mem::size_of::<ComputedStyle>();
        println!("ComputedStyle size = {size} bytes");
        assert!(
            size <= 384,
            "ComputedStyle grew beyond 384-byte Step P2 budget: {size} bytes"
        );
    }
}
