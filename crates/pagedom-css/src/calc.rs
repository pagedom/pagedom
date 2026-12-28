//! CSS Values and Units Level 4 math expression parser & evaluator
//! (`calc()`, `min()`, `max()`, `clamp()`).
//!
//! Supports `+`, `-`, `*`, `/`, parenthesized sub-expressions, nested math
//! functions, all Pagedom length units (`pt`, `px`, `mm`, `cm`, `in`, `pc`, `Q`, `em`, `rem`,
//! `ch`, `ex`, `lh`, `rlh`, `vw`, `vh`, `vmin`, `vmax`), percentages (`%`), and unitless numbers
//! with strict dimensional checking and recursion depth bounds.

use std::sync::Arc;

use cssparser::{Parser, Token};

use crate::{CalcSize, CssParseError, Pt};

/// Hard recursion depth limit protecting against maliciously nested `calc((((...))))`.
const MAX_CALC_DEPTH: usize = 32;

/// Extra CSS Values & Units Level 4 context passed during cascade resolution.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnitContext {
    pub em: Pt,
    pub rem: Pt,
    pub lh: Pt,
    pub rlh: Pt,
    pub vw_100: Pt,
    pub vh_100: Pt,
}

impl UnitContext {
    /// Creates a [`UnitContext`] using default `1.2 * em` / `1.2 * rem` line-heights and
    /// standard A4 content box dimensions (`451.28pt × 697.89pt`) as viewport fallbacks.
    #[must_use]
    pub fn from_fonts(em: Pt, rem: Pt) -> Self {
        Self {
            em,
            rem,
            lh: Pt(em.raw() * 1.2),
            rlh: Pt(rem.raw() * 1.2),
            vw_100: Pt(595.28 - 144.0),
            vh_100: Pt(841.89 - 144.0),
        }
    }
}

/// Optional Level 4 font/viewport unit coefficients inside a [`CalcExpr::Linear`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExtraUnits {
    pub lh: f32,
    pub rlh: f32,
    pub vw: f32,
    pub vh: f32,
    pub vmin: f32,
    pub vmax: f32,
}

impl ExtraUnits {
    #[must_use]
    pub fn is_zero(self) -> bool {
        self.lh == 0.0
            && self.rlh == 0.0
            && self.vw == 0.0
            && self.vh == 0.0
            && self.vmin == 0.0
            && self.vmax == 0.0
    }

    #[must_use]
    pub fn all_finite(self) -> bool {
        self.lh.is_finite()
            && self.rlh.is_finite()
            && self.vw.is_finite()
            && self.vh.is_finite()
            && self.vmin.is_finite()
            && self.vmax.is_finite()
    }

    #[must_use]
    pub fn resolve(self, ctx: UnitContext) -> f32 {
        let vw = ctx.vw_100.raw() / 100.0;
        let vh = ctx.vh_100.raw() / 100.0;
        let vmin = vw.min(vh);
        let vmax = vw.max(vh);
        self.lh * ctx.lh.raw()
            + self.rlh * ctx.rlh.raw()
            + self.vw * vw
            + self.vh * vh
            + self.vmin * vmin
            + self.vmax * vmax
    }

    #[must_use]
    pub fn scale(self, factor: f32) -> Self {
        Self {
            lh: self.lh * factor,
            rlh: self.rlh * factor,
            vw: self.vw * factor,
            vh: self.vh * factor,
            vmin: self.vmin * factor,
            vmax: self.vmax * factor,
        }
    }

    #[must_use]
    pub fn add_units(self, rhs: Self) -> Self {
        Self {
            lh: self.lh + rhs.lh,
            rlh: self.rlh + rhs.rlh,
            vw: self.vw + rhs.vw,
            vh: self.vh + rhs.vh,
            vmin: self.vmin + rhs.vmin,
            vmax: self.vmax + rhs.vmax,
        }
    }
}

/// Parsed CSS length math expression tree (unresolved `em`/`rem`/`%`/Level-4 units).
#[derive(Debug, Clone, PartialEq)]
pub enum CalcExpr {
    /// Linear combination `pt + em * font_size + rem * root_font_size + extra + (percent / 100) * ref`.
    Linear {
        pt: f32,
        em: f32,
        rem: f32,
        percent: f32,
        extra: ExtraUnits,
    },
    Min(Vec<Self>),
    Max(Vec<Self>),
    Clamp {
        min: Box<Self>,
        val: Box<Self>,
        max: Box<Self>,
    },
}

impl CalcExpr {
    /// Returns `true` if this expression does not contain any percentage term.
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

    /// Evaluates this expression into PDF points given `em`, `rem`, and `percent_base`.
    #[must_use]
    pub fn resolve(&self, em_font_size: Pt, rem_font_size: Pt, percent_base: Pt) -> Pt {
        self.resolve_with_context(
            UnitContext::from_fonts(em_font_size, rem_font_size),
            percent_base,
        )
    }

    /// Evaluates this expression into PDF points given a full [`UnitContext`] and `percent_base`.
    #[must_use]
    pub fn resolve_with_context(&self, ctx: UnitContext, percent_base: Pt) -> Pt {
        match self {
            Self::Linear {
                pt,
                em,
                rem,
                percent,
                extra,
            } => {
                let raw = *pt
                    + *em * ctx.em.raw()
                    + *rem * ctx.rem.raw()
                    + extra.resolve(ctx)
                    + (*percent / 100.0) * percent_base.raw();
                Pt(if raw.is_finite() { raw } else { 0.0 })
            }
            Self::Min(items) => {
                let v = items
                    .iter()
                    .map(|item| item.resolve_with_context(ctx, percent_base).raw())
                    .fold(f32::INFINITY, f32::min);
                Pt(if v.is_finite() { v } else { 0.0 })
            }
            Self::Max(items) => {
                let v = items
                    .iter()
                    .map(|item| item.resolve_with_context(ctx, percent_base).raw())
                    .fold(f32::NEG_INFINITY, f32::max);
                Pt(if v.is_finite() { v } else { 0.0 })
            }
            Self::Clamp { min, val, max } => {
                let lo = min.resolve_with_context(ctx, percent_base).raw();
                let v = val.resolve_with_context(ctx, percent_base).raw();
                let hi = max.resolve_with_context(ctx, percent_base).raw();
                let clamped = v.min(hi).max(lo);
                Pt(if clamped.is_finite() { clamped } else { 0.0 })
            }
        }
    }

    /// Evaluates this expression if and only if it uses no relative or `%` terms.
    #[must_use]
    pub fn resolve_absolute(&self) -> Option<Pt> {
        match self {
            Self::Linear {
                pt,
                em,
                rem,
                percent,
                extra,
            } => {
                if *em == 0.0 && *rem == 0.0 && *percent == 0.0 && extra.is_zero() && pt.is_finite()
                {
                    Some(Pt(*pt))
                } else {
                    None
                }
            }
            Self::Min(items) => {
                let mut acc = f32::INFINITY;
                for item in items {
                    acc = acc.min(item.resolve_absolute()?.raw());
                }
                acc.is_finite().then_some(Pt(acc))
            }
            Self::Max(items) => {
                let mut acc = f32::NEG_INFINITY;
                for item in items {
                    acc = acc.max(item.resolve_absolute()?.raw());
                }
                acc.is_finite().then_some(Pt(acc))
            }
            Self::Clamp { min, val, max } => {
                let lo = min.resolve_absolute()?.raw();
                let v = val.resolve_absolute()?.raw();
                let hi = max.resolve_absolute()?.raw();
                let res = v.min(hi).max(lo);
                res.is_finite().then_some(Pt(res))
            }
        }
    }

    /// Folds `em` and `rem` against resolved font sizes into a [`CalcSize`]
    /// (retaining only percentage terms for layout-time resolution).
    #[must_use]
    pub fn to_calc_size(&self, em_font_size: Pt, rem_font_size: Pt) -> CalcSize {
        self.to_calc_size_with_context(UnitContext::from_fonts(em_font_size, rem_font_size))
    }

    /// Folds font-relative and viewport-relative units against `ctx` into a [`CalcSize`]
    /// (retaining only percentage terms for layout-time resolution).
    #[must_use]
    pub fn to_calc_size_with_context(&self, ctx: UnitContext) -> CalcSize {
        match self {
            Self::Linear {
                pt,
                em,
                rem,
                percent,
                extra,
            } => {
                let abs = *pt + *em * ctx.em.raw() + *rem * ctx.rem.raw() + extra.resolve(ctx);
                CalcSize::Linear {
                    percent: if percent.is_finite() { *percent } else { 0.0 },
                    length: Pt(if abs.is_finite() { abs } else { 0.0 }),
                }
            }
            Self::Min(items) => {
                let resolved: Vec<CalcSize> = items
                    .iter()
                    .map(|i| i.to_calc_size_with_context(ctx))
                    .collect();
                if resolved.iter().all(CalcSize::is_percent_free) {
                    let v = resolved
                        .iter()
                        .map(|i| i.evaluate(Pt::ZERO).raw())
                        .fold(f32::INFINITY, f32::min);
                    CalcSize::Linear {
                        percent: 0.0,
                        length: Pt(if v.is_finite() { v } else { 0.0 }),
                    }
                } else {
                    CalcSize::Min(resolved)
                }
            }
            Self::Max(items) => {
                let resolved: Vec<CalcSize> = items
                    .iter()
                    .map(|i| i.to_calc_size_with_context(ctx))
                    .collect();
                if resolved.iter().all(CalcSize::is_percent_free) {
                    let v = resolved
                        .iter()
                        .map(|i| i.evaluate(Pt::ZERO).raw())
                        .fold(f32::NEG_INFINITY, f32::max);
                    CalcSize::Linear {
                        percent: 0.0,
                        length: Pt(if v.is_finite() { v } else { 0.0 }),
                    }
                } else {
                    CalcSize::Max(resolved)
                }
            }
            Self::Clamp { min, val, max } => {
                let lo = min.to_calc_size_with_context(ctx);
                let v = val.to_calc_size_with_context(ctx);
                let hi = max.to_calc_size_with_context(ctx);
                if lo.is_percent_free() && v.is_percent_free() && hi.is_percent_free() {
                    let clamped = v
                        .evaluate(Pt::ZERO)
                        .raw()
                        .min(hi.evaluate(Pt::ZERO).raw())
                        .max(lo.evaluate(Pt::ZERO).raw());
                    CalcSize::Linear {
                        percent: 0.0,
                        length: Pt(if clamped.is_finite() { clamped } else { 0.0 }),
                    }
                } else {
                    CalcSize::Clamp {
                        min: Box::new(lo),
                        val: Box::new(v),
                        max: Box::new(hi),
                    }
                }
            }
        }
    }

    fn scale(&self, factor: f32) -> Result<Self, CssParseError> {
        if !factor.is_finite() {
            return Err(CssParseError);
        }
        match self {
            Self::Linear {
                pt,
                em,
                rem,
                percent,
                extra,
            } => {
                let res = Self::Linear {
                    pt: *pt * factor,
                    em: *em * factor,
                    rem: *rem * factor,
                    percent: *percent * factor,
                    extra: extra.scale(factor),
                };
                if res.all_finite() {
                    Ok(res)
                } else {
                    Err(CssParseError)
                }
            }
            Self::Min(items) => {
                let scaled: Result<Vec<_>, _> = items.iter().map(|i| i.scale(factor)).collect();
                if factor >= 0.0 {
                    Ok(Self::Min(scaled?))
                } else {
                    Ok(Self::Max(scaled?))
                }
            }
            Self::Max(items) => {
                let scaled: Result<Vec<_>, _> = items.iter().map(|i| i.scale(factor)).collect();
                if factor >= 0.0 {
                    Ok(Self::Max(scaled?))
                } else {
                    Ok(Self::Min(scaled?))
                }
            }
            Self::Clamp { min, val, max } => {
                let lo = min.scale(factor)?;
                let v = val.scale(factor)?;
                let hi = max.scale(factor)?;
                if factor >= 0.0 {
                    Ok(Self::Clamp {
                        min: Box::new(lo),
                        val: Box::new(v),
                        max: Box::new(hi),
                    })
                } else {
                    Ok(Self::Clamp {
                        min: Box::new(hi),
                        val: Box::new(v),
                        max: Box::new(lo),
                    })
                }
            }
        }
    }

    fn all_finite(&self) -> bool {
        match self {
            Self::Linear {
                pt,
                em,
                rem,
                percent,
                extra,
            } => {
                pt.is_finite()
                    && em.is_finite()
                    && rem.is_finite()
                    && percent.is_finite()
                    && extra.all_finite()
            }
            Self::Min(items) | Self::Max(items) => items.iter().all(Self::all_finite),
            Self::Clamp { min, val, max } => {
                min.all_finite() && val.all_finite() && max.all_finite()
            }
        }
    }

    fn add(self, rhs: Self) -> Result<Self, CssParseError> {
        match (self, rhs) {
            (
                Self::Linear {
                    pt: lhs_points,
                    em: lhs_em,
                    rem: lhs_root_em,
                    percent: lhs_percent,
                    extra: lhs_extra,
                },
                Self::Linear {
                    pt: rhs_points,
                    em: rhs_em,
                    rem: rhs_root_em,
                    percent: rhs_percent,
                    extra: rhs_extra,
                },
            ) => {
                let out = Self::Linear {
                    pt: lhs_points + rhs_points,
                    em: lhs_em + rhs_em,
                    rem: lhs_root_em + rhs_root_em,
                    percent: lhs_percent + rhs_percent,
                    extra: lhs_extra.add_units(rhs_extra),
                };
                if out.all_finite() {
                    Ok(out)
                } else {
                    Err(CssParseError)
                }
            }
            // Shift a `min`/`max`/`clamp` by a linear offset (distributes cleanly).
            (Self::Min(items), offset @ Self::Linear { .. })
            | (offset @ Self::Linear { .. }, Self::Min(items)) => {
                let shifted: Result<Vec<_>, _> =
                    items.into_iter().map(|i| i.add(offset.clone())).collect();
                Ok(Self::Min(shifted?))
            }
            (Self::Max(items), offset @ Self::Linear { .. })
            | (offset @ Self::Linear { .. }, Self::Max(items)) => {
                let shifted: Result<Vec<_>, _> =
                    items.into_iter().map(|i| i.add(offset.clone())).collect();
                Ok(Self::Max(shifted?))
            }
            (Self::Clamp { min, val, max }, offset @ Self::Linear { .. })
            | (offset @ Self::Linear { .. }, Self::Clamp { min, val, max }) => Ok(Self::Clamp {
                min: Box::new(min.add(offset.clone())?),
                val: Box::new(val.add(offset.clone())?),
                max: Box::new(max.add(offset)?),
            }),
            // Sum of two non-linear math functions: fall back to evaluating if absolute.
            (a, b) => {
                if let (Some(ap), Some(bp)) = (a.resolve_absolute(), b.resolve_absolute()) {
                    let pt = ap.raw() + bp.raw();
                    if pt.is_finite() {
                        Ok(Self::Linear {
                            pt,
                            em: 0.0,
                            rem: 0.0,
                            percent: 0.0,
                            extra: ExtraUnits::default(),
                        })
                    } else {
                        Err(CssParseError)
                    }
                } else {
                    Err(CssParseError)
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
enum MathValue {
    Number(f32),
    Length(CalcExpr),
}

#[derive(Debug, Clone, Copy)]
enum MathFn {
    Calc,
    Min,
    Max,
    Clamp,
}

fn classify_math_fn(name: &str) -> Option<MathFn> {
    if name.eq_ignore_ascii_case("calc") {
        Some(MathFn::Calc)
    } else if name.eq_ignore_ascii_case("min") {
        Some(MathFn::Min)
    } else if name.eq_ignore_ascii_case("max") {
        Some(MathFn::Max)
    } else if name.eq_ignore_ascii_case("clamp") {
        Some(MathFn::Clamp)
    } else {
        None
    }
}

/// Parses a CSS length math function (`calc()`, `min()`, `max()`, or `clamp()`).
///
/// # Errors
/// Returns [`CssParseError`] if the next token is not a math function or the
/// expression is syntactically/dimensionally invalid.
pub fn parse_math_length(input: &mut Parser<'_, '_>) -> Result<Arc<CalcExpr>, CssParseError> {
    let val = parse_math_function(input, 0)?;
    match val {
        MathValue::Length(expr) => Ok(Arc::new(expr)),
        MathValue::Number(_) => Err(CssParseError),
    }
}

/// Parses a CSS unitless number math function (`calc()`, `min()`, `max()`, or `clamp()`).
///
/// # Errors
/// Returns [`CssParseError`] if the next token is not a math function or does
/// not evaluate to a finite unitless number.
pub fn parse_math_number(input: &mut Parser<'_, '_>) -> Result<f32, CssParseError> {
    let val = parse_math_function(input, 0)?;
    match val {
        MathValue::Number(n) if n.is_finite() => Ok(n),
        _ => Err(CssParseError),
    }
}

fn parse_math_function(
    input: &mut Parser<'_, '_>,
    depth: usize,
) -> Result<MathValue, CssParseError> {
    if depth >= MAX_CALC_DEPTH {
        return Err(CssParseError);
    }
    let fn_kind = match input.next().map_err(|_| CssParseError)? {
        Token::Function(name) => classify_math_fn(name).ok_or(CssParseError)?,
        _ => return Err(CssParseError),
    };

    input
        .parse_nested_block(|args| {
            let res = match fn_kind {
                MathFn::Calc => parse_calc_sum(args, depth + 1),
                MathFn::Min => parse_min_max_args(args, false, depth + 1),
                MathFn::Max => parse_min_max_args(args, true, depth + 1),
                MathFn::Clamp => parse_clamp_args(args, depth + 1),
            };
            let value = res.map_err(|_| args.new_custom_error(()))?;
            args.skip_whitespace();
            if !args.is_exhausted() {
                return Err(args.new_custom_error(()));
            }
            Ok(value)
        })
        .map_err(|_: cssparser::ParseError<'_, ()>| CssParseError)
}

fn parse_min_max_args(
    input: &mut Parser<'_, '_>,
    is_max: bool,
    depth: usize,
) -> Result<MathValue, CssParseError> {
    let first = parse_calc_sum(input, depth)?;
    match first {
        MathValue::Number(mut acc) => {
            while input.try_parse(Parser::expect_comma).is_ok() {
                match parse_calc_sum(input, depth)? {
                    MathValue::Number(n) => {
                        acc = if is_max { acc.max(n) } else { acc.min(n) };
                    }
                    MathValue::Length(_) => return Err(CssParseError),
                }
            }
            Ok(MathValue::Number(acc))
        }
        MathValue::Length(first_expr) => {
            let mut items = vec![first_expr];
            while input.try_parse(Parser::expect_comma).is_ok() {
                match parse_calc_sum(input, depth)? {
                    MathValue::Length(expr) => items.push(expr),
                    MathValue::Number(_) => return Err(CssParseError),
                }
            }
            if items.len() == 1 {
                return Ok(MathValue::Length(items.remove(0)));
            }
            if items.iter().all(|e| e.resolve_absolute().is_some()) {
                let mut acc = if is_max {
                    f32::NEG_INFINITY
                } else {
                    f32::INFINITY
                };
                for item in &items {
                    let pt = item.resolve_absolute().ok_or(CssParseError)?.raw();
                    acc = if is_max { acc.max(pt) } else { acc.min(pt) };
                }
                return Ok(MathValue::Length(CalcExpr::Linear {
                    pt: acc,
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: ExtraUnits::default(),
                }));
            }
            Ok(MathValue::Length(if is_max {
                CalcExpr::Max(items)
            } else {
                CalcExpr::Min(items)
            }))
        }
    }
}

fn parse_clamp_args(input: &mut Parser<'_, '_>, depth: usize) -> Result<MathValue, CssParseError> {
    let lower = parse_calc_sum(input, depth)?;
    input.expect_comma().map_err(|_| CssParseError)?;
    let preferred = parse_calc_sum(input, depth)?;
    input.expect_comma().map_err(|_| CssParseError)?;
    let upper = parse_calc_sum(input, depth)?;

    match (lower, preferred, upper) {
        (MathValue::Number(lo), MathValue::Number(v), MathValue::Number(hi)) => {
            Ok(MathValue::Number(v.min(hi).max(lo)))
        }
        (MathValue::Length(lo), MathValue::Length(v), MathValue::Length(hi)) => {
            if let (Some(lo_pt), Some(v_pt), Some(hi_pt)) = (
                lo.resolve_absolute(),
                v.resolve_absolute(),
                hi.resolve_absolute(),
            ) {
                return Ok(MathValue::Length(CalcExpr::Linear {
                    pt: v_pt.raw().min(hi_pt.raw()).max(lo_pt.raw()),
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: ExtraUnits::default(),
                }));
            }
            Ok(MathValue::Length(CalcExpr::Clamp {
                min: Box::new(lo),
                val: Box::new(v),
                max: Box::new(hi),
            }))
        }
        _ => Err(CssParseError),
    }
}

fn parse_calc_sum(input: &mut Parser<'_, '_>, depth: usize) -> Result<MathValue, CssParseError> {
    let mut lhs = parse_calc_product(input, depth)?;

    loop {
        let state = input.state();
        input.skip_whitespace();
        let Ok(op) = input.next().cloned() else {
            input.reset(&state);
            break;
        };
        let is_sub = match op {
            Token::Delim('+') => false,
            Token::Delim('-') => true,
            _ => {
                input.reset(&state);
                break;
            }
        };

        let rhs = parse_calc_product(input, depth)?;
        lhs = match (lhs, rhs) {
            (MathValue::Number(a), MathValue::Number(b)) => {
                let res = if is_sub { a - b } else { a + b };
                if !res.is_finite() {
                    return Err(CssParseError);
                }
                MathValue::Number(res)
            }
            (MathValue::Length(a), MathValue::Length(b)) => {
                let b_signed = if is_sub { b.scale(-1.0)? } else { b };
                MathValue::Length(a.add(b_signed)?)
            }
            _ => return Err(CssParseError),
        };
    }

    Ok(lhs)
}

fn parse_calc_product(
    input: &mut Parser<'_, '_>,
    depth: usize,
) -> Result<MathValue, CssParseError> {
    let mut lhs = parse_calc_value(input, depth)?;

    loop {
        let state = input.state();
        input.skip_whitespace();
        let Ok(op) = input.next().cloned() else {
            input.reset(&state);
            break;
        };
        let is_div = match op {
            Token::Delim('*') => false,
            Token::Delim('/') => true,
            _ => {
                input.reset(&state);
                break;
            }
        };

        let rhs = parse_calc_value(input, depth)?;
        lhs = if is_div {
            match (lhs, rhs) {
                (MathValue::Number(a), MathValue::Number(b)) => {
                    if b == 0.0 || !b.is_finite() {
                        return Err(CssParseError);
                    }
                    let res = a / b;
                    if !res.is_finite() {
                        return Err(CssParseError);
                    }
                    MathValue::Number(res)
                }
                (MathValue::Length(a), MathValue::Number(b)) => {
                    if b == 0.0 || !b.is_finite() {
                        return Err(CssParseError);
                    }
                    MathValue::Length(a.scale(1.0 / b)?)
                }
                _ => return Err(CssParseError),
            }
        } else {
            match (lhs, rhs) {
                (MathValue::Number(a), MathValue::Number(b)) => {
                    let res = a * b;
                    if !res.is_finite() {
                        return Err(CssParseError);
                    }
                    MathValue::Number(res)
                }
                (MathValue::Length(a), MathValue::Number(b))
                | (MathValue::Number(b), MathValue::Length(a)) => MathValue::Length(a.scale(b)?),
                (MathValue::Length(_), MathValue::Length(_)) => return Err(CssParseError),
            }
        };
    }

    Ok(lhs)
}

#[allow(clippy::too_many_lines)]
fn parse_calc_value(input: &mut Parser<'_, '_>, depth: usize) -> Result<MathValue, CssParseError> {
    if depth >= MAX_CALC_DEPTH {
        return Err(CssParseError);
    }
    input.skip_whitespace();
    let state = input.state();
    let token = input.next().map_err(|_| CssParseError)?.clone();
    match token {
        Token::Number { value, .. } => {
            if !value.is_finite() {
                return Err(CssParseError);
            }
            Ok(MathValue::Number(value))
        }
        Token::Dimension { value, unit, .. } => {
            if !value.is_finite() {
                return Err(CssParseError);
            }
            let zero = ExtraUnits::default();
            let expr = if unit.eq_ignore_ascii_case("pt") {
                CalcExpr::Linear {
                    pt: value,
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("px") {
                CalcExpr::Linear {
                    pt: Pt::from_px(value).raw(),
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("mm") {
                CalcExpr::Linear {
                    pt: Pt::from_mm(value).raw(),
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("cm") {
                CalcExpr::Linear {
                    pt: Pt::from_cm(value).raw(),
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("in") {
                CalcExpr::Linear {
                    pt: Pt::from_in(value).raw(),
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("pc") {
                CalcExpr::Linear {
                    pt: value * 12.0,
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("q") {
                CalcExpr::Linear {
                    pt: value * (72.0 / 101.6),
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("em") {
                CalcExpr::Linear {
                    pt: 0.0,
                    em: value,
                    rem: 0.0,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("ch") || unit.eq_ignore_ascii_case("ex") {
                CalcExpr::Linear {
                    pt: 0.0,
                    em: value * 0.5,
                    rem: 0.0,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("rem") {
                CalcExpr::Linear {
                    pt: 0.0,
                    em: 0.0,
                    rem: value,
                    percent: 0.0,
                    extra: zero,
                }
            } else if unit.eq_ignore_ascii_case("lh") {
                CalcExpr::Linear {
                    pt: 0.0,
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: ExtraUnits { lh: value, ..zero },
                }
            } else if unit.eq_ignore_ascii_case("rlh") {
                CalcExpr::Linear {
                    pt: 0.0,
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: ExtraUnits { rlh: value, ..zero },
                }
            } else if unit.eq_ignore_ascii_case("vw") {
                CalcExpr::Linear {
                    pt: 0.0,
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: ExtraUnits { vw: value, ..zero },
                }
            } else if unit.eq_ignore_ascii_case("vh") {
                CalcExpr::Linear {
                    pt: 0.0,
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: ExtraUnits { vh: value, ..zero },
                }
            } else if unit.eq_ignore_ascii_case("vmin") {
                CalcExpr::Linear {
                    pt: 0.0,
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: ExtraUnits {
                        vmin: value,
                        ..zero
                    },
                }
            } else if unit.eq_ignore_ascii_case("vmax") {
                CalcExpr::Linear {
                    pt: 0.0,
                    em: 0.0,
                    rem: 0.0,
                    percent: 0.0,
                    extra: ExtraUnits {
                        vmax: value,
                        ..zero
                    },
                }
            } else {
                return Err(CssParseError);
            };
            if expr.all_finite() {
                Ok(MathValue::Length(expr))
            } else {
                Err(CssParseError)
            }
        }
        Token::Percentage { unit_value, .. } => {
            let percent = unit_value * 100.0;
            if !percent.is_finite() {
                return Err(CssParseError);
            }
            Ok(MathValue::Length(CalcExpr::Linear {
                pt: 0.0,
                em: 0.0,
                rem: 0.0,
                percent,
                extra: ExtraUnits::default(),
            }))
        }
        Token::Delim('+' | '-') => {
            let negate = matches!(token, Token::Delim('-'));
            let inner = parse_calc_value(input, depth + 1)?;
            if negate {
                match inner {
                    MathValue::Number(n) => {
                        let res = -n;
                        if res.is_finite() {
                            Ok(MathValue::Number(res))
                        } else {
                            Err(CssParseError)
                        }
                    }
                    MathValue::Length(expr) => Ok(MathValue::Length(expr.scale(-1.0)?)),
                }
            } else {
                Ok(inner)
            }
        }
        Token::ParenthesisBlock => input
            .parse_nested_block(|inner| {
                let v = parse_calc_sum(inner, depth + 1).map_err(|_| inner.new_custom_error(()))?;
                inner.skip_whitespace();
                if !inner.is_exhausted() {
                    return Err(inner.new_custom_error(()));
                }
                Ok(v)
            })
            .map_err(|_: cssparser::ParseError<'_, ()>| CssParseError),
        Token::Function(_) => {
            input.reset(&state);
            parse_math_function(input, depth)
        }
        _ => Err(CssParseError),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cssparser::ParserInput;

    fn parse_len(s: &str) -> Result<Arc<CalcExpr>, CssParseError> {
        let mut input = ParserInput::new(s);
        let mut parser = Parser::new(&mut input);
        let expr = parse_math_length(&mut parser)?;
        parser.skip_whitespace();
        assert!(parser.is_exhausted());
        Ok(expr)
    }

    #[test]
    fn evaluates_arithmetic_precedence_and_units() {
        let expr = parse_len("calc(1in + 2 * 12pt - 16px / 2)").unwrap();
        // 72 + 24 - 6 = 90pt
        let resolved = expr.resolve_absolute().unwrap();
        assert!((resolved.raw() - 90.0).abs() < 1e-3);
    }

    #[test]
    fn preserves_mixed_percentage_and_lengths() {
        let expr = parse_len("calc(100% - 24pt)").unwrap();
        assert!(expr.resolve_absolute().is_none());
        let size = expr.to_calc_size(Pt(12.0), Pt(12.0));
        assert!((size.evaluate(Pt(400.0)).raw() - 376.0).abs() < 1e-3);
    }

    #[test]
    fn evaluates_min_max_and_clamp() {
        let m = parse_len("min(100%, 300pt)").unwrap();
        let sz = m.to_calc_size(Pt(12.0), Pt(12.0));
        assert!((sz.evaluate(Pt(500.0)).raw() - 300.0).abs() < 1e-3);
        assert!((sz.evaluate(Pt(200.0)).raw() - 200.0).abs() < 1e-3);

        let c = parse_len("clamp(10pt, 1.5em, 20pt)").unwrap();
        let sz_small = c.to_calc_size(Pt(10.0), Pt(12.0));
        assert!((sz_small.evaluate(Pt::ZERO).raw() - 15.0).abs() < 1e-3);
        let sz_large = c.to_calc_size(Pt(20.0), Pt(12.0));
        assert!((sz_large.evaluate(Pt::ZERO).raw() - 20.0).abs() < 1e-3);
    }

    #[test]
    fn rejects_invalid_dimensions_and_div_by_zero() {
        assert!(parse_len("calc(10pt * 10pt)").is_err());
        assert!(parse_len("calc(10pt / 0)").is_err());
        assert!(parse_len("calc(10pt + 5)").is_err());
        assert!(parse_len("calc(5 + 3)").is_err());
    }

    #[test]
    fn evaluates_unary_plus_and_minus_before_parens_and_functions() {
        let neg_paren = parse_len("calc(-(10pt + 2pt))").unwrap();
        assert!((neg_paren.resolve_absolute().unwrap().raw() - (-12.0)).abs() < 1e-3);

        let pos_min = parse_len("calc(+min(10pt, 20pt))").unwrap();
        assert!((pos_min.resolve_absolute().unwrap().raw() - 10.0).abs() < 1e-3);

        // In CSS tokenization, `-calc(` is a single `Function("-calc")` token, so unary `-`
        // before a math function uses whitespace or parentheses (`- calc(...)` / `-(calc(...))`).
        let neg_calc = parse_len("calc(- calc(5pt))").unwrap();
        assert!((neg_calc.resolve_absolute().unwrap().raw() - (-5.0)).abs() < 1e-3);

        let neg_max = parse_len("calc(2 * - max(3pt, 4pt))").unwrap();
        assert!((neg_max.resolve_absolute().unwrap().raw() - (-8.0)).abs() < 1e-3);
    }
}
