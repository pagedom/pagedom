//! CSS Color Level 4 & 5 parsers and color-space conversions:
//! - `hsl()` / `hsla()` (legacy comma & modern space syntax)
//! - `hwb()`
//! - `oklab()` and `oklch()` (Björn Ottosson `OKLab` perceptual space)
//! - `lab()` and `lch()` (CIE L*a*b* D50 with Bradford adaptation to sRGB D65)
//! - `color-mix(in <colorspace> [<hue-interp> hue], <color> [p%], <color> [p%])`

#![allow(clippy::many_single_char_names)]

use std::f32::consts::PI;

use cssparser::{Parser, Token, color};

use crate::values::ColorValue;
use crate::{Color, ColorScheme, CssParseError};

/// Maximum recursion depth for relative-color channel math expressions.
const MAX_CHANNEL_EXPR_DEPTH: usize = 32;

/// Color space for CSS Color Level 5 relative color syntax (`<space>(from <color> ...)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelativeColorSpace {
    Rgb,
    Hsl,
    Hwb,
    Oklab,
    Oklch,
    Lab,
    Lch,
}

impl RelativeColorSpace {
    #[must_use]
    const fn channel_names(self) -> [&'static str; 3] {
        match self {
            Self::Rgb => ["r", "g", "b"],
            Self::Hsl => ["h", "s", "l"],
            Self::Hwb => ["h", "w", "b"],
            Self::Oklab | Self::Lab => ["l", "a", "b"],
            Self::Oklch | Self::Lch => ["l", "c", "h"],
        }
    }

    #[must_use]
    const fn pct_scales(self) -> [f32; 3] {
        match self {
            Self::Rgb => [255.0, 255.0, 255.0],
            Self::Hsl | Self::Hwb => [360.0, 100.0, 100.0],
            Self::Oklab => [1.0, 0.4, 0.4],
            Self::Oklch => [1.0, 0.4, 360.0],
            Self::Lab => [100.0, 125.0, 125.0],
            Self::Lch => [100.0, 150.0, 360.0],
        }
    }

    #[must_use]
    const fn hue_channel(self) -> Option<usize> {
        match self {
            Self::Hsl | Self::Hwb => Some(0),
            Self::Oklch | Self::Lch => Some(2),
            Self::Rgb | Self::Oklab | Self::Lab => None,
        }
    }
}

/// Arithmetic expression referencing relative-color channels (`r`, `g`, `b`, `h`, `s`, `l`, `w`, `c`, `a`, `alpha`).
#[derive(Debug, Clone, PartialEq)]
pub enum ChannelExpr {
    Num(f32),
    /// Channel index: `0..=2` for color components, `3` for `alpha`.
    Channel(u8),
    Neg(Box<Self>),
    Add(Box<Self>, Box<Self>),
    Sub(Box<Self>, Box<Self>),
    Mul(Box<Self>, Box<Self>),
    Div(Box<Self>, Box<Self>),
    Min(Vec<Self>),
    Max(Vec<Self>),
    Clamp {
        min: Box<Self>,
        val: Box<Self>,
        max: Box<Self>,
    },
}

impl ChannelExpr {
    #[must_use]
    pub fn eval(&self, channels: [f32; 4]) -> f32 {
        let v = match self {
            Self::Num(n) => *n,
            Self::Channel(idx) => channels[(*idx as usize).min(3)],
            Self::Neg(inner) => -inner.eval(channels),
            Self::Add(a, b) => a.eval(channels) + b.eval(channels),
            Self::Sub(a, b) => a.eval(channels) - b.eval(channels),
            Self::Mul(a, b) => a.eval(channels) * b.eval(channels),
            Self::Div(a, b) => {
                let d = b.eval(channels);
                if d.abs() < 1e-12 {
                    0.0
                } else {
                    a.eval(channels) / d
                }
            }
            Self::Min(items) => items
                .iter()
                .map(|i| i.eval(channels))
                .fold(f32::INFINITY, f32::min),
            Self::Max(items) => items
                .iter()
                .map(|i| i.eval(channels))
                .fold(f32::NEG_INFINITY, f32::max),
            Self::Clamp { min, val, max } => {
                let lo = min.eval(channels);
                let hi = max.eval(channels);
                val.eval(channels).min(hi).max(lo)
            }
        };
        if v.is_finite() { v } else { 0.0 }
    }
}

/// Deferred CSS Color Level 5 relative color expression.
#[derive(Debug, Clone, PartialEq)]
pub struct RelativeColor {
    pub space: RelativeColorSpace,
    pub origin: ColorValue,
    pub channels: [ChannelExpr; 3],
    pub alpha: ChannelExpr,
}

impl RelativeColor {
    /// Evaluates this relative color against `current_color` and `scheme`.
    #[must_use]
    pub fn resolve(&self, current_color: Color, scheme: ColorScheme) -> Color {
        let origin_srgb = self.origin.to_srgb_with_scheme(current_color, scheme);
        evaluate_relative(self.space, origin_srgb, &self.channels, &self.alpha)
    }
}

/// Deferred `color-mix()` expression when at least one operand depends on `currentColor` / `light-dark()`.
#[derive(Debug, Clone, PartialEq)]
pub struct DeferredColorMix {
    space: MixColorSpace,
    hue_interp: HueInterpolation,
    c1: ColorValue,
    w1: f32,
    c2: ColorValue,
    w2: f32,
    alpha_mult: f32,
}

impl DeferredColorMix {
    /// Evaluates this deferred `color-mix()` against `current_color` and `scheme`.
    #[must_use]
    pub fn resolve(&self, current_color: Color, scheme: ColorScheme) -> Color {
        let c1 = self.c1.to_srgb_with_scheme(current_color, scheme);
        let c2 = self.c2.to_srgb_with_scheme(current_color, scheme);
        mix_colors(
            c1,
            self.w1,
            c2,
            self.w2,
            self.alpha_mult,
            self.space,
            self.hue_interp,
        )
    }
}

/// Target interpolation color space for `color-mix(in <space>, ...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MixColorSpace {
    Srgb,
    SrgbLinear,
    Oklab,
    Oklch,
    Lab,
    Lch,
    Hsl,
    Hwb,
}

/// Hue interpolation method for polar color spaces (`hsl`, `hwb`, `lch`, `oklch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum HueInterpolation {
    #[default]
    Shorter,
    Longer,
    Increasing,
    Decreasing,
}

/// Parses `hsl(...)` or `hsla(...)` arguments (both legacy comma and modern space+slash syntax).
pub(crate) fn parse_hsl_args(input: &mut Parser<'_, '_>) -> Result<Color, CssParseError> {
    let h = parse_hue_deg(input)?;
    let uses_commas = input.try_parse(Parser::expect_comma).is_ok();
    let s = parse_percent_or_number(input, 100.0)?.clamp(0.0, 100.0);
    if uses_commas {
        input.expect_comma().map_err(|_| CssParseError)?;
    }
    let l = parse_percent_or_number(input, 100.0)?.clamp(0.0, 100.0);
    let a = parse_optional_alpha(input, uses_commas)?;
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    let (r, g, b) = hsl_to_srgb(h, s, l);
    Ok(srgb_f32_to_color(r, g, b, a))
}

/// Parses `hwb(H W B [/ alpha])` arguments.
pub(crate) fn parse_hwb_args(input: &mut Parser<'_, '_>) -> Result<Color, CssParseError> {
    let h = parse_hue_deg(input)?;
    let w = parse_percent_or_number(input, 100.0)?.clamp(0.0, 100.0);
    let b = parse_percent_or_number(input, 100.0)?.clamp(0.0, 100.0);
    let a = parse_optional_alpha(input, false)?;
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    let (r, g, bl) = hwb_to_srgb(h, w, b);
    Ok(srgb_f32_to_color(r, g, bl, a))
}

/// Parses `oklab(L a b [/ alpha])` arguments.
pub(crate) fn parse_oklab_args(input: &mut Parser<'_, '_>) -> Result<Color, CssParseError> {
    let l = parse_component_or_none(input, 1.0)?.clamp(0.0, 1.0);
    let a_ch = parse_component_or_none(input, 0.4)?;
    let b_ch = parse_component_or_none(input, 0.4)?;
    let alpha = parse_optional_alpha(input, false)?;
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    let (r, g, b) = oklab_to_srgb(l, a_ch, b_ch);
    Ok(srgb_f32_to_color(r, g, b, alpha))
}

/// Parses `oklch(L C H [/ alpha])` arguments.
pub(crate) fn parse_oklch_args(input: &mut Parser<'_, '_>) -> Result<Color, CssParseError> {
    let l = parse_component_or_none(input, 1.0)?.clamp(0.0, 1.0);
    let c = parse_component_or_none(input, 0.4)?.max(0.0);
    let h = parse_hue_deg(input)?;
    let alpha = parse_optional_alpha(input, false)?;
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    let rad = h.to_radians();
    let (r, g, b) = oklab_to_srgb(l, c * rad.cos(), c * rad.sin());
    Ok(srgb_f32_to_color(r, g, b, alpha))
}

/// Parses `lab(L a b [/ alpha])` arguments (CIE L*a*b* D50).
pub(crate) fn parse_lab_args(input: &mut Parser<'_, '_>) -> Result<Color, CssParseError> {
    let l = parse_component_or_none(input, 100.0)?.clamp(0.0, 100.0);
    let a_ch = parse_component_or_none(input, 125.0)?;
    let b_ch = parse_component_or_none(input, 125.0)?;
    let alpha = parse_optional_alpha(input, false)?;
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    let (r, g, b) = lab_to_srgb(l, a_ch, b_ch);
    Ok(srgb_f32_to_color(r, g, b, alpha))
}

/// Parses `lch(L C H [/ alpha])` arguments (CIE LCH D50).
pub(crate) fn parse_lch_args(input: &mut Parser<'_, '_>) -> Result<Color, CssParseError> {
    let l = parse_component_or_none(input, 100.0)?.clamp(0.0, 100.0);
    let c = parse_component_or_none(input, 150.0)?.max(0.0);
    let h = parse_hue_deg(input)?;
    let alpha = parse_optional_alpha(input, false)?;
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    let rad = h.to_radians();
    let (r, g, b) = lab_to_srgb(l, c * rad.cos(), c * rad.sin());
    Ok(srgb_f32_to_color(r, g, b, alpha))
}

/// Maximum recursion depth for nested color expressions (`color-mix`, `light-dark`, relative colors).
pub(crate) const MAX_COLOR_DEPTH: usize = 32;

/// Parses `light-dark(<color>, <color>)` arguments.
pub(crate) fn parse_light_dark_args(
    input: &mut Parser<'_, '_>,
    depth: usize,
) -> Result<ColorValue, CssParseError> {
    if depth >= MAX_COLOR_DEPTH {
        return Err(CssParseError);
    }
    let light = crate::values::parse_color_with_depth(input, depth)?;
    input.expect_comma().map_err(|_| CssParseError)?;
    let dark = crate::values::parse_color_with_depth(input, depth)?;
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    Ok(ColorValue::LightDark(Box::new(light), Box::new(dark)))
}

/// Parses a CSS Color Level 5 relative color `from <origin> <c0> <c1> <c2> [/ <alpha>]`.
pub(crate) fn parse_relative_color_args(
    space: RelativeColorSpace,
    input: &mut Parser<'_, '_>,
    depth: usize,
) -> Result<ColorValue, CssParseError> {
    if depth >= MAX_COLOR_DEPTH {
        return Err(CssParseError);
    }
    input
        .expect_ident_matching("from")
        .map_err(|_| CssParseError)?;
    let origin = crate::values::parse_color_with_depth(input, depth)?;
    let names = space.channel_names();
    let scales = space.pct_scales();
    let hue_idx = space.hue_channel();

    let c0 = parse_channel_expr(input, names, scales[0], hue_idx == Some(0), 0)?;
    let c1 = parse_channel_expr(input, names, scales[1], hue_idx == Some(1), 0)?;
    let c2 = parse_channel_expr(input, names, scales[2], hue_idx == Some(2), 0)?;
    let alpha = if input.is_exhausted() {
        ChannelExpr::Channel(3)
    } else {
        input.expect_delim('/').map_err(|_| CssParseError)?;
        parse_channel_expr(input, names, 1.0, false, 0)?
    };
    if !input.is_exhausted() {
        return Err(CssParseError);
    }

    match origin {
        ColorValue::Color(c) => Ok(ColorValue::Color(evaluate_relative(
            space,
            c,
            &[c0, c1, c2],
            &alpha,
        ))),
        ColorValue::Cmyk(cmyk) => Ok(ColorValue::Color(evaluate_relative(
            space,
            cmyk.to_srgb(),
            &[c0, c1, c2],
            &alpha,
        ))),
        deferred => Ok(ColorValue::Relative(Box::new(RelativeColor {
            space,
            origin: deferred,
            channels: [c0, c1, c2],
            alpha,
        }))),
    }
}

fn evaluate_relative(
    space: RelativeColorSpace,
    origin: Color,
    exprs: &[ChannelExpr; 3],
    alpha_expr: &ChannelExpr,
) -> Color {
    let r = f32::from(origin.r) / 255.0;
    let g = f32::from(origin.g) / 255.0;
    let b = f32::from(origin.b) / 255.0;
    let a = f32::from(origin.a) / 255.0;

    let orig = match space {
        RelativeColorSpace::Rgb => [r * 255.0, g * 255.0, b * 255.0, a],
        RelativeColorSpace::Hsl => {
            let (h, s, l) = srgb_to_hsl(r, g, b);
            [h.unwrap_or(0.0), s, l, a]
        }
        RelativeColorSpace::Hwb => {
            let (h, w, bl) = srgb_to_hwb(r, g, b);
            [h.unwrap_or(0.0), w, bl, a]
        }
        RelativeColorSpace::Oklab => {
            let (l, oa, ob) = srgb_to_oklab(r, g, b);
            [l, oa, ob, a]
        }
        RelativeColorSpace::Oklch => {
            let (l, c, h) = srgb_to_oklch(r, g, b);
            [l, c, h.unwrap_or(0.0), a]
        }
        RelativeColorSpace::Lab => {
            let (l, la, lb) = srgb_to_lab(r, g, b);
            [l, la, lb, a]
        }
        RelativeColorSpace::Lch => {
            let (l, c, h) = srgb_to_lch(r, g, b);
            [l, c, h.unwrap_or(0.0), a]
        }
    };

    let c0 = exprs[0].eval(orig);
    let c1 = exprs[1].eval(orig);
    let c2 = exprs[2].eval(orig);
    let out_a = alpha_expr.eval(orig).clamp(0.0, 1.0);

    let (or, og, ob) = match space {
        RelativeColorSpace::Rgb => (
            (c0 / 255.0).clamp(0.0, 1.0),
            (c1 / 255.0).clamp(0.0, 1.0),
            (c2 / 255.0).clamp(0.0, 1.0),
        ),
        RelativeColorSpace::Hsl => hsl_to_srgb(c0, c1.clamp(0.0, 100.0), c2.clamp(0.0, 100.0)),
        RelativeColorSpace::Hwb => hwb_to_srgb(c0, c1.clamp(0.0, 100.0), c2.clamp(0.0, 100.0)),
        RelativeColorSpace::Oklab => oklab_to_srgb(c0.clamp(0.0, 1.0), c1, c2),
        RelativeColorSpace::Oklch => {
            let l = c0.clamp(0.0, 1.0);
            let c = c1.max(0.0);
            let rad = c2.rem_euclid(360.0).to_radians();
            oklab_to_srgb(l, c * rad.cos(), c * rad.sin())
        }
        RelativeColorSpace::Lab => lab_to_srgb(c0.clamp(0.0, 100.0), c1, c2),
        RelativeColorSpace::Lch => {
            let l = c0.clamp(0.0, 100.0);
            let c = c1.max(0.0);
            let rad = c2.rem_euclid(360.0).to_radians();
            lab_to_srgb(l, c * rad.cos(), c * rad.sin())
        }
    };

    srgb_f32_to_color(or, og, ob, out_a)
}

fn parse_channel_expr(
    input: &mut Parser<'_, '_>,
    names: [&'static str; 3],
    pct_scale: f32,
    is_hue: bool,
    depth: usize,
) -> Result<ChannelExpr, CssParseError> {
    if depth > MAX_CHANNEL_EXPR_DEPTH {
        return Err(CssParseError);
    }
    let tok = input.next().map_err(|_| CssParseError)?.clone();
    match tok {
        Token::Ident(ident) => {
            if ident.eq_ignore_ascii_case("none") {
                Ok(ChannelExpr::Num(0.0))
            } else if ident.eq_ignore_ascii_case(names[0]) {
                Ok(ChannelExpr::Channel(0))
            } else if ident.eq_ignore_ascii_case(names[1]) {
                Ok(ChannelExpr::Channel(1))
            } else if ident.eq_ignore_ascii_case(names[2]) {
                Ok(ChannelExpr::Channel(2))
            } else if ident.eq_ignore_ascii_case("alpha") {
                Ok(ChannelExpr::Channel(3))
            } else {
                Err(CssParseError)
            }
        }
        Token::Number { value, .. } if value.is_finite() => Ok(ChannelExpr::Num(value)),
        Token::Percentage { unit_value, .. } if unit_value.is_finite() => {
            Ok(ChannelExpr::Num(unit_value * pct_scale))
        }
        Token::Dimension { value, unit, .. } if value.is_finite() && is_hue => {
            let deg = angle_to_deg(value, &unit)?;
            Ok(ChannelExpr::Num(deg))
        }
        Token::Function(name) if name.eq_ignore_ascii_case("calc") => input
            .parse_nested_block(|args| {
                parse_channel_sum(args, names, pct_scale, is_hue, depth + 1)
                    .and_then(|e| {
                        args.skip_whitespace();
                        if args.is_exhausted() {
                            Ok(e)
                        } else {
                            Err(CssParseError)
                        }
                    })
                    .map_err(|_| args.new_custom_error(()))
            })
            .map_err(|_: cssparser::ParseError<'_, ()>| CssParseError),
        Token::Function(name) if name.eq_ignore_ascii_case("min") => input
            .parse_nested_block(|args| {
                let items = parse_channel_list(args, names, pct_scale, is_hue, depth + 1)
                    .map_err(|_| args.new_custom_error(()))?;
                Ok(ChannelExpr::Min(items))
            })
            .map_err(|_: cssparser::ParseError<'_, ()>| CssParseError),
        Token::Function(name) if name.eq_ignore_ascii_case("max") => input
            .parse_nested_block(|args| {
                let items = parse_channel_list(args, names, pct_scale, is_hue, depth + 1)
                    .map_err(|_| args.new_custom_error(()))?;
                Ok(ChannelExpr::Max(items))
            })
            .map_err(|_: cssparser::ParseError<'_, ()>| CssParseError),
        Token::Function(name) if name.eq_ignore_ascii_case("clamp") => input
            .parse_nested_block(|args| {
                let items = parse_channel_list(args, names, pct_scale, is_hue, depth + 1)
                    .map_err(|_| args.new_custom_error(()))?;
                let Ok([min, val, max]): Result<[ChannelExpr; 3], _> = items.try_into() else {
                    return Err(args.new_custom_error(()));
                };
                Ok(ChannelExpr::Clamp {
                    min: Box::new(min),
                    val: Box::new(val),
                    max: Box::new(max),
                })
            })
            .map_err(|_: cssparser::ParseError<'_, ()>| CssParseError),
        Token::ParenthesisBlock => input
            .parse_nested_block(|args| {
                parse_channel_sum(args, names, pct_scale, is_hue, depth + 1)
                    .and_then(|e| {
                        args.skip_whitespace();
                        if args.is_exhausted() {
                            Ok(e)
                        } else {
                            Err(CssParseError)
                        }
                    })
                    .map_err(|_| args.new_custom_error(()))
            })
            .map_err(|_: cssparser::ParseError<'_, ()>| CssParseError),
        _ => Err(CssParseError),
    }
}

fn parse_channel_list(
    input: &mut Parser<'_, '_>,
    names: [&'static str; 3],
    pct_scale: f32,
    is_hue: bool,
    depth: usize,
) -> Result<Vec<ChannelExpr>, CssParseError> {
    let mut items = Vec::new();
    loop {
        items.push(parse_channel_sum(input, names, pct_scale, is_hue, depth)?);
        input.skip_whitespace();
        if input.try_parse(Parser::expect_comma).is_err() {
            break;
        }
    }
    input.skip_whitespace();
    if items.is_empty() || !input.is_exhausted() {
        return Err(CssParseError);
    }
    Ok(items)
}

fn parse_channel_sum(
    input: &mut Parser<'_, '_>,
    names: [&'static str; 3],
    pct_scale: f32,
    is_hue: bool,
    depth: usize,
) -> Result<ChannelExpr, CssParseError> {
    if depth > MAX_CHANNEL_EXPR_DEPTH {
        return Err(CssParseError);
    }
    let mut left = parse_channel_product(input, names, pct_scale, is_hue, depth)?;
    loop {
        input.skip_whitespace();
        let state = input.state();
        match input.next() {
            Ok(Token::Delim('+')) => {
                let right = parse_channel_product(input, names, pct_scale, is_hue, depth)?;
                left = ChannelExpr::Add(Box::new(left), Box::new(right));
            }
            Ok(Token::Delim('-')) => {
                let right = parse_channel_product(input, names, pct_scale, is_hue, depth)?;
                left = ChannelExpr::Sub(Box::new(left), Box::new(right));
            }
            _ => {
                input.reset(&state);
                break;
            }
        }
    }
    Ok(left)
}

fn parse_channel_product(
    input: &mut Parser<'_, '_>,
    names: [&'static str; 3],
    pct_scale: f32,
    is_hue: bool,
    depth: usize,
) -> Result<ChannelExpr, CssParseError> {
    if depth > MAX_CHANNEL_EXPR_DEPTH {
        return Err(CssParseError);
    }
    let mut left = parse_channel_unary(input, names, pct_scale, is_hue, depth)?;
    loop {
        input.skip_whitespace();
        let state = input.state();
        match input.next() {
            Ok(Token::Delim('*')) => {
                let right = parse_channel_unary(input, names, pct_scale, is_hue, depth)?;
                left = ChannelExpr::Mul(Box::new(left), Box::new(right));
            }
            Ok(Token::Delim('/')) => {
                let right = parse_channel_unary(input, names, pct_scale, is_hue, depth)?;
                left = ChannelExpr::Div(Box::new(left), Box::new(right));
            }
            _ => {
                input.reset(&state);
                break;
            }
        }
    }
    Ok(left)
}

fn parse_channel_unary(
    input: &mut Parser<'_, '_>,
    names: [&'static str; 3],
    pct_scale: f32,
    is_hue: bool,
    depth: usize,
) -> Result<ChannelExpr, CssParseError> {
    if depth > MAX_CHANNEL_EXPR_DEPTH {
        return Err(CssParseError);
    }
    input.skip_whitespace();
    let state = input.state();
    if matches!(input.next(), Ok(Token::Delim('-'))) {
        let inner = parse_channel_unary(input, names, pct_scale, is_hue, depth + 1)?;
        return Ok(ChannelExpr::Neg(Box::new(inner)));
    }
    input.reset(&state);
    if matches!(input.next(), Ok(Token::Delim('+'))) {
        return parse_channel_unary(input, names, pct_scale, is_hue, depth + 1);
    }
    input.reset(&state);
    parse_channel_expr(input, names, pct_scale, is_hue, depth)
}

fn angle_to_deg(value: f32, unit: &str) -> Result<f32, CssParseError> {
    if !value.is_finite() {
        return Err(CssParseError);
    }
    let deg = if unit.eq_ignore_ascii_case("deg") {
        value
    } else if unit.eq_ignore_ascii_case("rad") {
        value * (180.0 / PI)
    } else if unit.eq_ignore_ascii_case("grad") {
        value * 0.9
    } else if unit.eq_ignore_ascii_case("turn") {
        value * 360.0
    } else {
        return Err(CssParseError);
    };
    if deg.is_finite() {
        Ok(deg)
    } else {
        Err(CssParseError)
    }
}

/// Parses `color-mix(in <colorspace> [<hue-interp> hue], <color> [p%], <color> [p%])`.
/// Returns an immediate [`ColorValue::Color`] when both operands are concrete, or
/// [`ColorValue::Mix`] when either operand depends on `currentColor` / `light-dark()`.
pub(crate) fn parse_color_mix_args_value(
    input: &mut Parser<'_, '_>,
    depth: usize,
) -> Result<ColorValue, CssParseError> {
    if depth >= MAX_COLOR_DEPTH {
        return Err(CssParseError);
    }
    input
        .expect_ident_matching("in")
        .map_err(|_| CssParseError)?;
    let space_ident = input.expect_ident().map_err(|_| CssParseError)?.to_owned();
    let space = parse_mix_color_space(&space_ident)?;

    let hue_interp = if matches!(
        space,
        MixColorSpace::Hsl | MixColorSpace::Hwb | MixColorSpace::Lch | MixColorSpace::Oklch
    ) {
        input
            .try_parse(|p| {
                let ident = p.expect_ident().map_err(|_| CssParseError)?.to_owned();
                let method = if ident.eq_ignore_ascii_case("shorter") {
                    HueInterpolation::Shorter
                } else if ident.eq_ignore_ascii_case("longer") {
                    HueInterpolation::Longer
                } else if ident.eq_ignore_ascii_case("increasing") {
                    HueInterpolation::Increasing
                } else if ident.eq_ignore_ascii_case("decreasing") {
                    HueInterpolation::Decreasing
                } else {
                    return Err(CssParseError);
                };
                p.expect_ident_matching("hue").map_err(|_| CssParseError)?;
                Ok(method)
            })
            .unwrap_or_default()
    } else {
        HueInterpolation::Shorter
    };

    input.expect_comma().map_err(|_| CssParseError)?;
    let (c1, p1) = parse_mix_operand_value(input, depth)?;
    input.expect_comma().map_err(|_| CssParseError)?;
    let (c2, p2) = parse_mix_operand_value(input, depth)?;
    if !input.is_exhausted() {
        return Err(CssParseError);
    }

    let (w1, w2, alpha_mult) = normalize_mix_percentages(p1, p2)?;
    match (&c1, &c2) {
        (ColorValue::Color(a), ColorValue::Color(b)) => Ok(ColorValue::Color(mix_colors(
            *a, w1, *b, w2, alpha_mult, space, hue_interp,
        ))),
        (ColorValue::Cmyk(a), ColorValue::Color(b)) => Ok(ColorValue::Color(mix_colors(
            a.to_srgb(),
            w1,
            *b,
            w2,
            alpha_mult,
            space,
            hue_interp,
        ))),
        (ColorValue::Color(a), ColorValue::Cmyk(b)) => Ok(ColorValue::Color(mix_colors(
            *a,
            w1,
            b.to_srgb(),
            w2,
            alpha_mult,
            space,
            hue_interp,
        ))),
        (ColorValue::Cmyk(a), ColorValue::Cmyk(b)) => Ok(ColorValue::Color(mix_colors(
            a.to_srgb(),
            w1,
            b.to_srgb(),
            w2,
            alpha_mult,
            space,
            hue_interp,
        ))),
        _ => Ok(ColorValue::Mix(Box::new(DeferredColorMix {
            space,
            hue_interp,
            c1,
            w1,
            c2,
            w2,
            alpha_mult,
        }))),
    }
}

fn parse_mix_operand_value(
    input: &mut Parser<'_, '_>,
    depth: usize,
) -> Result<(ColorValue, Option<f32>), CssParseError> {
    if let Ok(pct) = input.try_parse(parse_mix_percentage) {
        let col = crate::values::parse_color_with_depth(input, depth)?;
        return Ok((col, Some(pct)));
    }
    let col = crate::values::parse_color_with_depth(input, depth)?;
    let pct = input.try_parse(parse_mix_percentage).ok();
    Ok((col, pct))
}

fn parse_mix_color_space(ident: &str) -> Result<MixColorSpace, CssParseError> {
    if ident.eq_ignore_ascii_case("srgb") {
        Ok(MixColorSpace::Srgb)
    } else if ident.eq_ignore_ascii_case("srgb-linear") {
        Ok(MixColorSpace::SrgbLinear)
    } else if ident.eq_ignore_ascii_case("oklab") {
        Ok(MixColorSpace::Oklab)
    } else if ident.eq_ignore_ascii_case("oklch") {
        Ok(MixColorSpace::Oklch)
    } else if ident.eq_ignore_ascii_case("lab") {
        Ok(MixColorSpace::Lab)
    } else if ident.eq_ignore_ascii_case("lch") {
        Ok(MixColorSpace::Lch)
    } else if ident.eq_ignore_ascii_case("hsl") {
        Ok(MixColorSpace::Hsl)
    } else if ident.eq_ignore_ascii_case("hwb") {
        Ok(MixColorSpace::Hwb)
    } else {
        Err(CssParseError)
    }
}

fn parse_mix_percentage(input: &mut Parser<'_, '_>) -> Result<f32, CssParseError> {
    match input.next().map_err(|_| CssParseError)? {
        Token::Percentage { unit_value, .. } if unit_value.is_finite() => {
            let pct = *unit_value * 100.0;
            if (0.0..=100.0).contains(&pct) {
                Ok(pct)
            } else {
                Err(CssParseError)
            }
        }
        _ => Err(CssParseError),
    }
}

/// Normalizes CSS Color 5 `color-mix()` percentages into `(w1, w2, alpha_multiplier)`.
fn normalize_mix_percentages(
    p1: Option<f32>,
    p2: Option<f32>,
) -> Result<(f32, f32, f32), CssParseError> {
    let (mut a, mut b) = match (p1, p2) {
        (None, None) => (50.0, 50.0),
        (Some(x), None) => (x, 100.0 - x),
        (None, Some(y)) => (100.0 - y, y),
        (Some(x), Some(y)) => (x, y),
    };
    let sum = a + b;
    if sum <= 0.0 {
        return Err(CssParseError);
    }
    let alpha_mult = if sum < 100.0 { sum / 100.0 } else { 1.0 };
    if (sum - 100.0).abs() > 1e-6 {
        a = a / sum * 100.0;
        b = b / sum * 100.0;
    }
    Ok((a / 100.0, b / 100.0, alpha_mult))
}

fn mix_colors(
    c1: Color,
    w1: f32,
    c2: Color,
    w2: f32,
    alpha_mult: f32,
    space: MixColorSpace,
    hue_interp: HueInterpolation,
) -> Color {
    let a1 = f32::from(c1.a) / 255.0;
    let a2 = f32::from(c2.a) / 255.0;
    let out_a_pre = (w1 * a1 + w2 * a2).clamp(0.0, 1.0);
    let final_a = (out_a_pre * alpha_mult).clamp(0.0, 1.0);
    if out_a_pre <= 1e-6 {
        return Color::rgba(0, 0, 0, (final_a * 255.0).round() as u8);
    }

    let r1 = f32::from(c1.r) / 255.0;
    let g1 = f32::from(c1.g) / 255.0;
    let b1 = f32::from(c1.b) / 255.0;
    let r2 = f32::from(c2.r) / 255.0;
    let g2 = f32::from(c2.g) / 255.0;
    let b2 = f32::from(c2.b) / 255.0;

    let mix_premul = |x1: f32, x2: f32| (w1 * a1 * x1 + w2 * a2 * x2) / out_a_pre;

    let (r, g, b) = match space {
        MixColorSpace::Srgb => (mix_premul(r1, r2), mix_premul(g1, g2), mix_premul(b1, b2)),
        MixColorSpace::SrgbLinear => {
            let lr = mix_premul(srgb_to_linear(r1), srgb_to_linear(r2));
            let lg = mix_premul(srgb_to_linear(g1), srgb_to_linear(g2));
            let lb = mix_premul(srgb_to_linear(b1), srgb_to_linear(b2));
            (linear_to_srgb(lr), linear_to_srgb(lg), linear_to_srgb(lb))
        }
        MixColorSpace::Oklab => {
            let (l1, oa1, ob1) = srgb_to_oklab(r1, g1, b1);
            let (l2, oa2, ob2) = srgb_to_oklab(r2, g2, b2);
            oklab_to_srgb(
                mix_premul(l1, l2),
                mix_premul(oa1, oa2),
                mix_premul(ob1, ob2),
            )
        }
        MixColorSpace::Oklch => {
            let (l1, oa1, ob1) = srgb_to_oklab(r1, g1, b1);
            let (l2, oa2, ob2) = srgb_to_oklab(r2, g2, b2);
            let (ch1, h1) = rect_to_polar(oa1, ob1);
            let (ch2, h2) = rect_to_polar(oa2, ob2);
            let l = mix_premul(l1, l2);
            let ch = mix_premul(ch1, ch2);
            let h = interpolate_hue(h1, h2, w2, hue_interp);
            let rad = h.to_radians();
            oklab_to_srgb(l, ch * rad.cos(), ch * rad.sin())
        }
        MixColorSpace::Lab => {
            let (l1, la1, lb1) = srgb_to_lab(r1, g1, b1);
            let (l2, la2, lb2) = srgb_to_lab(r2, g2, b2);
            lab_to_srgb(
                mix_premul(l1, l2),
                mix_premul(la1, la2),
                mix_premul(lb1, lb2),
            )
        }
        MixColorSpace::Lch => {
            let (l1, la1, lb1) = srgb_to_lab(r1, g1, b1);
            let (l2, la2, lb2) = srgb_to_lab(r2, g2, b2);
            let (ch1, h1) = rect_to_polar(la1, lb1);
            let (ch2, h2) = rect_to_polar(la2, lb2);
            let l = mix_premul(l1, l2);
            let ch = mix_premul(ch1, ch2);
            let h = interpolate_hue(h1, h2, w2, hue_interp);
            let rad = h.to_radians();
            lab_to_srgb(l, ch * rad.cos(), ch * rad.sin())
        }
        MixColorSpace::Hsl => {
            let (h1, s1, l1) = srgb_to_hsl(r1, g1, b1);
            let (h2, s2, l2) = srgb_to_hsl(r2, g2, b2);
            let h = interpolate_hue(h1, h2, w2, hue_interp);
            let s = mix_premul(s1, s2);
            let l = mix_premul(l1, l2);
            hsl_to_srgb(h, s, l)
        }
        MixColorSpace::Hwb => {
            let (h1, wh1, bl1) = srgb_to_hwb(r1, g1, b1);
            let (h2, wh2, bl2) = srgb_to_hwb(r2, g2, b2);
            let h = interpolate_hue(h1, h2, w2, hue_interp);
            let wh = mix_premul(wh1, wh2);
            let bl = mix_premul(bl1, bl2);
            hwb_to_srgb(h, wh, bl)
        }
    };

    srgb_f32_to_color(r, g, b, final_a)
}

fn rect_to_polar(a: f32, b: f32) -> (f32, Option<f32>) {
    let c = a.hypot(b);
    if c < 1e-5 {
        (0.0, None)
    } else {
        let mut h = b.atan2(a).to_degrees();
        if h < 0.0 {
            h += 360.0;
        }
        (c, Some(h))
    }
}

fn interpolate_hue(h1: Option<f32>, h2: Option<f32>, t: f32, method: HueInterpolation) -> f32 {
    let (mut a, mut b) = match (h1, h2) {
        (None, None) => return 0.0,
        (Some(x), None) => return x.rem_euclid(360.0),
        (None, Some(y)) => return y.rem_euclid(360.0),
        (Some(x), Some(y)) => (x.rem_euclid(360.0), y.rem_euclid(360.0)),
    };

    let diff = b - a;
    match method {
        HueInterpolation::Shorter => {
            if diff > 180.0 {
                a += 360.0;
            } else if diff < -180.0 {
                b += 360.0;
            }
        }
        HueInterpolation::Longer => {
            if 0.0 < diff && diff < 180.0 {
                a += 360.0;
            } else if -180.0 < diff && diff <= 0.0 {
                b += 360.0;
            }
        }
        HueInterpolation::Increasing => {
            if b < a {
                b += 360.0;
            }
        }
        HueInterpolation::Decreasing => {
            if a < b {
                a += 360.0;
            }
        }
    }
    (a + t * (b - a)).rem_euclid(360.0)
}

// ---------------------------------------------------------------------------
// Token helpers
// ---------------------------------------------------------------------------

fn parse_hue_deg(input: &mut Parser<'_, '_>) -> Result<f32, CssParseError> {
    match input.next().map_err(|_| CssParseError)? {
        Token::Ident(ident) if ident.eq_ignore_ascii_case("none") => Ok(0.0),
        Token::Number { value, .. } if value.is_finite() => Ok(value.rem_euclid(360.0)),
        Token::Dimension { value, unit, .. } if value.is_finite() => {
            let deg = if unit.eq_ignore_ascii_case("deg") {
                *value
            } else if unit.eq_ignore_ascii_case("rad") {
                *value * (180.0 / PI)
            } else if unit.eq_ignore_ascii_case("grad") {
                *value * 0.9
            } else if unit.eq_ignore_ascii_case("turn") {
                *value * 360.0
            } else {
                return Err(CssParseError);
            };
            Ok(deg.rem_euclid(360.0))
        }
        _ => Err(CssParseError),
    }
}

fn parse_percent_or_number(
    input: &mut Parser<'_, '_>,
    pct_scale: f32,
) -> Result<f32, CssParseError> {
    match input.next().map_err(|_| CssParseError)? {
        Token::Ident(ident) if ident.eq_ignore_ascii_case("none") => Ok(0.0),
        Token::Percentage { unit_value, .. } if unit_value.is_finite() => {
            Ok(*unit_value * pct_scale)
        }
        Token::Number { value, .. } if value.is_finite() => Ok(*value),
        _ => Err(CssParseError),
    }
}

fn parse_component_or_none(
    input: &mut Parser<'_, '_>,
    pct_scale: f32,
) -> Result<f32, CssParseError> {
    parse_percent_or_number(input, pct_scale)
}

fn parse_optional_alpha(
    input: &mut Parser<'_, '_>,
    uses_commas: bool,
) -> Result<f32, CssParseError> {
    if input.is_exhausted() {
        return Ok(1.0);
    }
    if uses_commas {
        input.expect_comma().map_err(|_| CssParseError)?;
    } else {
        input.expect_delim('/').map_err(|_| CssParseError)?;
    }
    match input.next().map_err(|_| CssParseError)? {
        Token::Ident(ident) if ident.eq_ignore_ascii_case("none") => Ok(0.0),
        Token::Number { value, .. } if value.is_finite() => Ok(value.clamp(0.0, 1.0)),
        Token::Percentage { unit_value, .. } if unit_value.is_finite() => {
            Ok(unit_value.clamp(0.0, 1.0))
        }
        _ => Err(CssParseError),
    }
}

fn srgb_f32_to_color(r: f32, g: f32, b: f32, a: f32) -> Color {
    Color::rgba(
        color::clamp_unit_f32(r),
        color::clamp_unit_f32(g),
        color::clamp_unit_f32(b),
        color::clamp_unit_f32(a),
    )
}

// ---------------------------------------------------------------------------
// Color Space Conversion Math (CSS Color 4)
// ---------------------------------------------------------------------------

fn srgb_to_linear(c: f32) -> f32 {
    let abs = c.abs();
    let sign = if c < 0.0 { -1.0 } else { 1.0 };
    if abs <= 0.04045 {
        c / 12.92
    } else {
        sign * ((abs + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f32) -> f32 {
    let clamped = c.clamp(0.0, 1.0);
    if clamped <= 0.003_130_8 {
        12.92 * clamped
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    }
}

fn hsl_to_srgb(h_deg: f32, s_pct: f32, l_pct: f32) -> (f32, f32, f32) {
    let h = h_deg.rem_euclid(360.0);
    let s = (s_pct / 100.0).clamp(0.0, 1.0);
    let l = (l_pct / 100.0).clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c * 0.5;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (r1 + m, g1 + m, b1 + m)
}

fn srgb_to_hsl(r: f32, g: f32, b: f32) -> (Option<f32>, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let l = f32::midpoint(max, min);
    if d < 1e-6 {
        return (None, 0.0, l * 100.0);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let mut h = if (max - r).abs() < 1e-6 {
        60.0 * (((g - b) / d) % 6.0)
    } else if (max - g).abs() < 1e-6 {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    if h < 0.0 {
        h += 360.0;
    }
    (Some(h), s * 100.0, l * 100.0)
}

fn hwb_to_srgb(h_deg: f32, w_pct: f32, b_pct: f32) -> (f32, f32, f32) {
    let w = (w_pct / 100.0).clamp(0.0, 1.0);
    let b = (b_pct / 100.0).clamp(0.0, 1.0);
    if w + b >= 1.0 {
        let gray = w / (w + b);
        return (gray, gray, gray);
    }
    let (r, g, bl) = hsl_to_srgb(h_deg, 100.0, 50.0);
    let scale = 1.0 - w - b;
    (r * scale + w, g * scale + w, bl * scale + w)
}

fn srgb_to_hwb(r: f32, g: f32, b: f32) -> (Option<f32>, f32, f32) {
    let (h, _, _) = srgb_to_hsl(r, g, b);
    let w = r.min(g).min(b) * 100.0;
    let bl = (1.0 - r.max(g).max(b)) * 100.0;
    (h, w, bl)
}

#[allow(clippy::excessive_precision)]
fn oklab_to_srgb(l: f32, a: f32, b: f32) -> (f32, f32, f32) {
    let l_ = l + 0.396_337_777_4 * a + 0.215_803_757_3 * b;
    let m_ = l - 0.105_561_345_8 * a - 0.063_854_172_8 * b;
    let s_ = l - 0.089_484_177_5 * a - 1.291_485_548_0 * b;

    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;

    let lr = 4.076_741_662_1 * l3 - 3.307_711_591_3 * m3 + 0.230_969_929_2 * s3;
    let lg = -1.268_438_004_6 * l3 + 2.609_757_401_1 * m3 - 0.341_319_396_5 * s3;
    let lb = -0.004_196_086_3 * l3 - 0.703_418_614_7 * m3 + 1.707_614_701_0 * s3;

    (linear_to_srgb(lr), linear_to_srgb(lg), linear_to_srgb(lb))
}

#[allow(clippy::excessive_precision)]
fn srgb_to_oklab(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let lr = srgb_to_linear(r);
    let lg = srgb_to_linear(g);
    let lb = srgb_to_linear(b);

    let l = (0.412_221_470_8 * lr + 0.536_332_536_3 * lg + 0.051_445_992_9 * lb).cbrt();
    let m = (0.211_903_498_2 * lr + 0.680_699_545_1 * lg + 0.107_396_956_6 * lb).cbrt();
    let s = (0.088_302_461_9 * lr + 0.281_718_837_6 * lg + 0.629_978_700_5 * lb).cbrt();

    let ol = 0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s;
    let oa = 1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s;
    let ob = 0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s;
    (ol, oa, ob)
}

fn srgb_to_oklch(r: f32, g: f32, b: f32) -> (f32, f32, Option<f32>) {
    let (l, a, ob) = srgb_to_oklab(r, g, b);
    let (c, h) = rect_to_polar(a, ob);
    (l, c, h)
}

fn srgb_to_lch(r: f32, g: f32, b: f32) -> (f32, f32, Option<f32>) {
    let (l, a, lb) = srgb_to_lab(r, g, b);
    let (c, h) = rect_to_polar(a, lb);
    (l, c, h)
}

#[allow(clippy::excessive_precision)]
fn lab_to_srgb(l: f32, a: f32, b: f32) -> (f32, f32, f32) {
    // CIE Lab (D50) -> XYZ-D50
    const KAPPA: f32 = 24389.0 / 27.0;
    const EPSILON: f32 = 216.0 / 24389.0;
    const D50_X: f32 = 0.3457 / 0.3585;
    const D50_Y: f32 = 1.0;
    const D50_Z: f32 = (1.0 - 0.3457 - 0.3585) / 0.3585;

    let fy = (l + 16.0) / 116.0;
    let fx = a / 500.0 + fy;
    let fz = fy - b / 200.0;

    let xr = if fx * fx * fx > EPSILON {
        fx * fx * fx
    } else {
        (116.0 * fx - 16.0) / KAPPA
    };
    let yr = if l > KAPPA * EPSILON {
        fy * fy * fy
    } else {
        l / KAPPA
    };
    let zr = if fz * fz * fz > EPSILON {
        fz * fz * fz
    } else {
        (116.0 * fz - 16.0) / KAPPA
    };

    let x50 = xr * D50_X;
    let y50 = yr * D50_Y;
    let z50 = zr * D50_Z;

    // Bradford D50 -> D65
    let x65 = 0.955_473_452_7 * x50 - 0.023_098_536_9 * y50 + 0.063_259_308_7 * z50;
    let y65 = -0.028_369_706_9 * x50 + 1.009_995_458_0 * y50 + 0.021_041_398_9 * z50;
    let z65 = 0.012_314_001_7 * x50 - 0.020_507_696_4 * y50 + 1.330_365_936_6 * z50;

    // XYZ-D65 -> linear sRGB
    let lr = 3.240_969_941_9 * x65 - 1.537_383_177_6 * y65 - 0.498_610_760_3 * z65;
    let lg = -0.969_243_636_3 * x65 + 1.875_967_501_5 * y65 + 0.041_555_057_4 * z65;
    let lb = 0.055_630_079_7 * x65 - 0.203_976_958_9 * y65 + 1.056_971_514_2 * z65;

    (linear_to_srgb(lr), linear_to_srgb(lg), linear_to_srgb(lb))
}

#[allow(clippy::excessive_precision)]
fn srgb_to_lab(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    const KAPPA: f32 = 24389.0 / 27.0;
    const EPSILON: f32 = 216.0 / 24389.0;
    const D50_X: f32 = 0.3457 / 0.3585;
    const D50_Y: f32 = 1.0;
    const D50_Z: f32 = (1.0 - 0.3457 - 0.3585) / 0.3585;

    let lr = srgb_to_linear(r);
    let lg = srgb_to_linear(g);
    let lb = srgb_to_linear(b);

    // linear sRGB -> XYZ-D65
    let x65 = 0.412_390_799_3 * lr + 0.357_584_339_4 * lg + 0.180_480_788_4 * lb;
    let y65 = 0.212_639_005_9 * lr + 0.715_168_678_8 * lg + 0.072_192_315_4 * lb;
    let z65 = 0.019_330_818_7 * lr + 0.119_194_779_8 * lg + 0.950_532_152_2 * lb;

    // Bradford D65 -> D50
    let x50 = 1.047_929_820_8 * x65 + 0.022_946_793_3 * y65 - 0.050_192_229_5 * z65;
    let y50 = 0.029_627_815_7 * x65 + 0.990_434_484_6 * y65 - 0.017_073_825_0 * z65;
    let z50 = -0.009_243_058_2 * x65 + 0.015_055_144_9 * y65 + 0.751_874_289_9 * z65;

    let f = |t: f32| {
        if t > EPSILON {
            t.cbrt()
        } else {
            (KAPPA * t + 16.0) / 116.0
        }
    };
    let fx = f(x50 / D50_X);
    let fy = f(y50 / D50_Y);
    let fz = f(z50 / D50_Z);

    let l = 116.0 * fy - 16.0;
    let a = 500.0 * (fx - fy);
    let b_out = 200.0 * (fy - fz);
    (l, a, b_out)
}

#[cfg(test)]
mod tests {
    use cssparser::ParserInput;

    use super::*;
    use crate::values::parse_color;

    fn eval_color(src: &str) -> Color {
        let mut input = ParserInput::new(src);
        let mut parser = Parser::new(&mut input);
        match parse_color(&mut parser).expect("valid color") {
            ColorValue::Color(c) => c,
            other => panic!("expected sRGB color, got {other:?}"),
        }
    }

    #[test]
    fn parses_hsl_hsla_and_hwb() {
        assert_eq!(eval_color("hsl(0, 100%, 50%)"), Color::rgb(255, 0, 0));
        assert_eq!(
            eval_color("hsl(120deg 100% 50% / 50%)"),
            Color::rgba(0, 255, 0, 128)
        );
        assert_eq!(
            eval_color("hsla(240, 100%, 50%, 0.5)"),
            Color::rgba(0, 0, 255, 128)
        );
        assert_eq!(eval_color("hwb(0 0% 0%)"), Color::rgb(255, 0, 0));
        assert_eq!(eval_color("hwb(120 50% 50%)"), Color::rgb(128, 128, 128));
    }

    #[test]
    fn parses_oklab_oklch_lab_lch() {
        // Pure white and black anchors
        assert_eq!(eval_color("oklab(100% 0 0)"), Color::WHITE);
        assert_eq!(eval_color("oklab(0% 0 0)"), Color::BLACK);
        assert_eq!(eval_color("oklch(1 0 0)"), Color::WHITE);
        assert_eq!(eval_color("lab(100% 0 0)"), Color::WHITE);
        assert_eq!(eval_color("lab(0 0 0)"), Color::BLACK);
        assert_eq!(eval_color("lch(100 0 0)"), Color::WHITE);

        // Vivid blue in OKLCH (approx #0f4c81 / royal blue family)
        let blue = eval_color("oklch(45% 0.14 250 / 80%)");
        assert!(blue.b > blue.r && blue.b > 120);
        assert_eq!(blue.a, 204);

        // Warm red in CIE LCH
        let red = eval_color("lch(53% 104 40deg)");
        assert!(red.r > 200 && red.g < 80);
    }

    #[test]
    fn parses_color_mix_across_color_spaces() {
        // 50/50 srgb mix of red and blue -> purple (#800080)
        assert_eq!(
            eval_color("color-mix(in srgb, #ff0000, #0000ff)"),
            Color::rgb(128, 0, 128)
        );
        // Weighted mix with alpha multiplier (< 100% sum)
        let faded = eval_color("color-mix(in srgb, #ff0000 25%, #0000ff 25%)");
        assert_eq!(faded.r, 128);
        assert_eq!(faded.b, 128);
        assert_eq!(faded.a, 128);

        // Perceptual OKLCH mix with explicit hue interpolation
        let ok =
            eval_color("color-mix(in oklch longer hue, oklch(60% 0.15 30), oklch(60% 0.15 60))");
        // Longer hue from 30 -> 60 goes around through cyan/blue (~225deg), so blue/green dominate over pure red.
        assert!(ok.g > 80 || ok.b > 80);

        // Nested color-mix inside color-mix
        let nested =
            eval_color("color-mix(in oklab, color-mix(in srgb, red 40%, white), navy 30%)");
        assert_eq!(nested.a, 255);
    }
}
