//! CSS Containment Level 3 Container Queries (`@container`, `container-type`,
//! `container-name`, and `container` shorthand).

use cssparser::{Parser, Token};

use crate::calc::UnitContext;
use crate::values::{Length, parse_length};
use crate::{CssParseError, Pt};

/// CSS `container-type` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContainerType {
    /// Not a size query container (default).
    #[default]
    Normal,
    /// Establishes an inline-axis size query container (`width` / `inline-size`).
    InlineSize,
    /// Establishes both inline-axis and block-axis size query containment.
    Size,
}

/// Which physical/logical axis a container size feature queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerAxis {
    /// `width` / `inline-size`
    InlineSize,
    /// `height` / `block-size`
    BlockSize,
}

/// Container `orientation` feature keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerOrientation {
    Portrait,
    Landscape,
}

/// Comparison operator for Media Queries Level 4 / Container Queries range syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
}

/// A single evaluated container size feature inside `@container (...)`.
#[derive(Debug, Clone, PartialEq)]
pub enum ContainerFeature {
    /// Length comparison along inline or block axis: `(min-width: ...)`, `(width >= ...)`,
    /// or double-bounded `(200px <= width <= 600px)`.
    SizeRange {
        axis: ContainerAxis,
        /// Lower bound `(length, inclusive)`.
        min: Option<(Length, bool)>,
        /// Upper bound `(length, inclusive)`.
        max: Option<(Length, bool)>,
    },
    /// Aspect-ratio comparison (`width / height`).
    AspectRatioRange {
        /// Lower bound `(ratio, inclusive)`.
        min: Option<(f32, bool)>,
        /// Upper bound `(ratio, inclusive)`.
        max: Option<(f32, bool)>,
    },
    /// Orientation (`portrait` when `height >= width`, `landscape` when `width > height`).
    Orientation(ContainerOrientation),
}

/// Boolean AST for a `@container` query condition.
#[derive(Debug, Clone, PartialEq)]
pub enum ContainerCondition {
    Not(Box<Self>),
    And(Vec<Self>),
    Or(Vec<Self>),
    Feature(ContainerFeature),
}

/// One `@container` query clause attached to every [`crate::StyleRule`] declared inside it.
#[derive(Debug, Clone, PartialEq)]
pub struct ContainerQueryClause {
    /// Optional container name filter (e.g. `@container card (min-width: 300px)`).
    pub name: Option<String>,
    /// Condition evaluated against the nearest matching ancestor query container.
    pub condition: ContainerCondition,
}

impl ContainerCondition {
    /// Returns `true` if evaluating this condition requires block-axis (`height`/`block-size`)
    /// containment (`container-type: size`).
    #[must_use]
    pub fn requires_block_size(&self) -> bool {
        match self {
            Self::Not(inner) => inner.requires_block_size(),
            Self::And(items) | Self::Or(items) => items.iter().any(Self::requires_block_size),
            Self::Feature(feat) => match feat {
                ContainerFeature::SizeRange { axis, .. } => *axis == ContainerAxis::BlockSize,
                ContainerFeature::AspectRatioRange { .. } | ContainerFeature::Orientation(_) => {
                    true
                }
            },
        }
    }

    /// Evaluates this condition against a container's resolved content-box `(width, height)`
    /// and its font/viewport [`UnitContext`].
    #[must_use]
    pub fn evaluate(&self, width: Pt, height: Pt, units: UnitContext) -> bool {
        match self {
            Self::Not(inner) => !inner.evaluate(width, height, units),
            Self::And(items) => items.iter().all(|c| c.evaluate(width, height, units)),
            Self::Or(items) => items.iter().any(|c| c.evaluate(width, height, units)),
            Self::Feature(feat) => feat.evaluate(width, height, units),
        }
    }
}

impl ContainerFeature {
    fn evaluate(&self, width: Pt, height: Pt, units: UnitContext) -> bool {
        const EPS: f32 = 1e-3;
        match self {
            Self::SizeRange { axis, min, max } => {
                let actual = match axis {
                    ContainerAxis::InlineSize => width.raw(),
                    ContainerAxis::BlockSize => height.raw(),
                };
                if !actual.is_finite() {
                    return false;
                }
                if let Some((min_len, inclusive)) = min {
                    let bound = min_len.resolve_with_context(units, units.em).raw();
                    if !bound.is_finite() {
                        return false;
                    }
                    let ok = if *inclusive {
                        actual + EPS >= bound
                    } else {
                        actual > bound + EPS
                    };
                    if !ok {
                        return false;
                    }
                }
                if let Some((max_len, inclusive)) = max {
                    let bound = max_len.resolve_with_context(units, units.em).raw();
                    if !bound.is_finite() {
                        return false;
                    }
                    let ok = if *inclusive {
                        actual <= bound + EPS
                    } else {
                        actual + EPS < bound
                    };
                    if !ok {
                        return false;
                    }
                }
                true
            }
            Self::AspectRatioRange { min, max } => {
                if !width.raw().is_finite() || !height.raw().is_finite() || height.raw() <= 0.0 {
                    return false;
                }
                let actual = width.raw() / height.raw();
                if !actual.is_finite() {
                    return false;
                }
                if let Some((bound, inclusive)) = min {
                    if !bound.is_finite() {
                        return false;
                    }
                    let ok = if *inclusive {
                        actual + EPS >= *bound
                    } else {
                        actual > *bound + EPS
                    };
                    if !ok {
                        return false;
                    }
                }
                if let Some((bound, inclusive)) = max {
                    if !bound.is_finite() {
                        return false;
                    }
                    let ok = if *inclusive {
                        actual <= *bound + EPS
                    } else {
                        actual + EPS < *bound
                    };
                    if !ok {
                        return false;
                    }
                }
                true
            }
            Self::Orientation(ori) => match ori {
                ContainerOrientation::Portrait => height.raw() + EPS >= width.raw(),
                ContainerOrientation::Landscape => width.raw() > height.raw() + EPS,
            },
        }
    }
}

fn is_forbidden_container_name(ident: &str) -> bool {
    ident.eq_ignore_ascii_case("none")
        || ident.eq_ignore_ascii_case("and")
        || ident.eq_ignore_ascii_case("not")
        || ident.eq_ignore_ascii_case("or")
        || ident.eq_ignore_ascii_case("initial")
        || ident.eq_ignore_ascii_case("inherit")
        || ident.eq_ignore_ascii_case("unset")
}

/// Parses `container-type: normal | inline-size | size`.
///
/// # Errors
/// Returns [`CssParseError`] on unrecognized keywords or trailing tokens.
pub fn parse_container_type(input: &mut Parser<'_, '_>) -> Result<ContainerType, CssParseError> {
    input.skip_whitespace();
    let ident = input.expect_ident().map_err(|_| CssParseError)?;
    let ct = if ident.eq_ignore_ascii_case("normal") {
        ContainerType::Normal
    } else if ident.eq_ignore_ascii_case("inline-size") {
        ContainerType::InlineSize
    } else if ident.eq_ignore_ascii_case("size") {
        ContainerType::Size
    } else {
        return Err(CssParseError);
    };
    input.skip_whitespace();
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    Ok(ct)
}

/// Parses `container-name: none | <custom-ident>+`.
///
/// # Errors
/// Returns [`CssParseError`] on forbidden identifiers or malformed tokens.
pub fn parse_container_name(input: &mut Parser<'_, '_>) -> Result<Vec<String>, CssParseError> {
    input.skip_whitespace();
    if input.try_parse(|p| p.expect_ident_matching("none")).is_ok() {
        input.skip_whitespace();
        if !input.is_exhausted() {
            return Err(CssParseError);
        }
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    while !input.is_exhausted() {
        let ident = input.expect_ident().map_err(|_| CssParseError)?;
        if is_forbidden_container_name(ident) {
            return Err(CssParseError);
        }
        names.push(ident.to_string());
        input.skip_whitespace();
    }
    if names.is_empty() {
        return Err(CssParseError);
    }
    Ok(names)
}

/// Parses the `container: <container-name> [/ <container-type>]` shorthand.
///
/// # Errors
/// Returns [`CssParseError`] if either side is malformed.
pub fn parse_container_shorthand(
    input: &mut Parser<'_, '_>,
) -> Result<(Vec<String>, ContainerType), CssParseError> {
    input.skip_whitespace();
    let mut names = Vec::new();
    if input.try_parse(|p| p.expect_ident_matching("none")).is_ok() {
        // Explicit `none` name.
    } else {
        loop {
            input.skip_whitespace();
            let state = input.state();
            if let Ok(Token::Ident(ident)) = input.next() {
                if is_forbidden_container_name(ident) {
                    return Err(CssParseError);
                }
                names.push(ident.to_string());
            } else {
                input.reset(&state);
                break;
            }
        }
        if names.is_empty() {
            return Err(CssParseError);
        }
    }

    input.skip_whitespace();
    if input.is_exhausted() {
        return Ok((names, ContainerType::Normal));
    }
    if input.expect_delim('/').is_err() {
        return Err(CssParseError);
    }
    let ct = parse_container_type(input)?;
    Ok((names, ct))
}

/// Maximum recursion depth for nested parenthesized `@container` conditions.
const MAX_CONDITION_DEPTH: usize = 32;

/// Parses a `@container [<name>] <container-condition>` prelude.
///
/// # Errors
/// Returns [`CssParseError`] when the prelude is empty or malformed.
pub fn parse_container_prelude(
    input: &mut Parser<'_, '_>,
) -> Result<ContainerQueryClause, CssParseError> {
    input.skip_whitespace();
    let state = input.state();
    let name = match input.next() {
        Ok(Token::Ident(ident)) if !is_forbidden_container_name(ident) => Some(ident.to_string()),
        _ => {
            input.reset(&state);
            None
        }
    };
    let condition = parse_condition(input, 0)?;
    input.skip_whitespace();
    if !input.is_exhausted() {
        return Err(CssParseError);
    }
    Ok(ContainerQueryClause { name, condition })
}

fn parse_condition(
    input: &mut Parser<'_, '_>,
    depth: usize,
) -> Result<ContainerCondition, CssParseError> {
    if depth >= MAX_CONDITION_DEPTH {
        return Err(CssParseError);
    }
    input.skip_whitespace();
    if input.try_parse(|p| p.expect_ident_matching("not")).is_ok() {
        let inner = parse_in_parens(input, depth + 1)?;
        input.skip_whitespace();
        if !input.is_exhausted() {
            return Err(CssParseError);
        }
        return Ok(ContainerCondition::Not(Box::new(inner)));
    }

    let first = parse_in_parens(input, depth + 1)?;
    let mut items = vec![first];
    let mut is_and: Option<bool> = None;

    loop {
        input.skip_whitespace();
        if input.is_exhausted() {
            break;
        }
        let op_and = if input.try_parse(|p| p.expect_ident_matching("and")).is_ok() {
            true
        } else if input.try_parse(|p| p.expect_ident_matching("or")).is_ok() {
            false
        } else {
            return Err(CssParseError);
        };
        if let Some(prev) = is_and
            && prev != op_and
        {
            return Err(CssParseError);
        }
        is_and = Some(op_and);
        items.push(parse_in_parens(input, depth + 1)?);
    }

    Ok(match is_and {
        None => items.pop().ok_or(CssParseError)?,
        Some(true) => ContainerCondition::And(items),
        Some(false) => ContainerCondition::Or(items),
    })
}

fn parse_in_parens(
    input: &mut Parser<'_, '_>,
    depth: usize,
) -> Result<ContainerCondition, CssParseError> {
    if depth >= MAX_CONDITION_DEPTH {
        return Err(CssParseError);
    }
    input.skip_whitespace();
    let token = input.next().map_err(|_| CssParseError)?.clone();
    match token {
        Token::ParenthesisBlock => input
            .parse_nested_block(|nested| {
                nested.skip_whitespace();
                let state = nested.state();
                let starts_with_cond = matches!(nested.next(), Ok(Token::ParenthesisBlock)) || {
                    nested.reset(&state);
                    nested.try_parse(|p| p.expect_ident_matching("not")).is_ok()
                };
                nested.reset(&state);
                let parsed = if starts_with_cond {
                    parse_condition(nested, depth + 1)
                } else {
                    parse_feature(nested).map(ContainerCondition::Feature)
                };
                parsed.map_err(|_| nested.new_custom_error(()))
            })
            .map_err(|_: cssparser::ParseError<'_, ()>| CssParseError),
        _ => Err(CssParseError),
    }
}

fn parse_axis_name(name: &str) -> Option<ContainerAxis> {
    if name.eq_ignore_ascii_case("width") || name.eq_ignore_ascii_case("inline-size") {
        Some(ContainerAxis::InlineSize)
    } else if name.eq_ignore_ascii_case("height") || name.eq_ignore_ascii_case("block-size") {
        Some(ContainerAxis::BlockSize)
    } else {
        None
    }
}

fn parse_ratio_value(input: &mut Parser<'_, '_>) -> Result<f32, CssParseError> {
    input.skip_whitespace();
    let num = match input.next().map_err(|_| CssParseError)? {
        Token::Number { value, .. } if value.is_finite() && *value > 0.0 => *value,
        _ => return Err(CssParseError),
    };
    input.skip_whitespace();
    if input.try_parse(|p| p.expect_delim('/')).is_ok() {
        input.skip_whitespace();
        let den = match input.next().map_err(|_| CssParseError)? {
            Token::Number { value, .. } if value.is_finite() && *value > 0.0 => *value,
            _ => return Err(CssParseError),
        };
        let ratio = num / den;
        if ratio.is_finite() && ratio > 0.0 {
            Ok(ratio)
        } else {
            Err(CssParseError)
        }
    } else {
        Ok(num)
    }
}

fn parse_range_op(input: &mut Parser<'_, '_>) -> Result<RangeOp, CssParseError> {
    input.skip_whitespace();
    match input.next().map_err(|_| CssParseError)? {
        Token::Delim('=') => Ok(RangeOp::Eq),
        Token::Delim('<') => {
            if input.try_parse(|p| p.expect_delim('=')).is_ok() {
                Ok(RangeOp::Le)
            } else {
                Ok(RangeOp::Lt)
            }
        }
        Token::Delim('>') => {
            if input.try_parse(|p| p.expect_delim('=')).is_ok() {
                Ok(RangeOp::Ge)
            } else {
                Ok(RangeOp::Gt)
            }
        }
        _ => Err(CssParseError),
    }
}

#[allow(clippy::too_many_lines)]
fn parse_feature(input: &mut Parser<'_, '_>) -> Result<ContainerFeature, CssParseError> {
    input.skip_whitespace();

    // 1. Try classic `feature: value` syntax (`min-width: 300px`, `orientation: landscape`, etc.)
    // or `feature <op> value` (`width >= 300px`, `aspect-ratio >= 16/9`).
    let state = input.state();
    if let Ok(ident) = input.expect_ident_cloned() {
        let lower = ident.to_ascii_lowercase();
        input.skip_whitespace();

        // Classic colon form: `feature: value`
        if input.try_parse(Parser::expect_colon).is_ok() {
            input.skip_whitespace();
            let feat = match lower.as_str() {
                "width" | "inline-size" => {
                    let len = parse_length(input)?;
                    ContainerFeature::SizeRange {
                        axis: ContainerAxis::InlineSize,
                        min: Some((len.clone(), true)),
                        max: Some((len, true)),
                    }
                }
                "min-width" | "min-inline-size" => ContainerFeature::SizeRange {
                    axis: ContainerAxis::InlineSize,
                    min: Some((parse_length(input)?, true)),
                    max: None,
                },
                "max-width" | "max-inline-size" => ContainerFeature::SizeRange {
                    axis: ContainerAxis::InlineSize,
                    min: None,
                    max: Some((parse_length(input)?, true)),
                },
                "height" | "block-size" => {
                    let len = parse_length(input)?;
                    ContainerFeature::SizeRange {
                        axis: ContainerAxis::BlockSize,
                        min: Some((len.clone(), true)),
                        max: Some((len, true)),
                    }
                }
                "min-height" | "min-block-size" => ContainerFeature::SizeRange {
                    axis: ContainerAxis::BlockSize,
                    min: Some((parse_length(input)?, true)),
                    max: None,
                },
                "max-height" | "max-block-size" => ContainerFeature::SizeRange {
                    axis: ContainerAxis::BlockSize,
                    min: None,
                    max: Some((parse_length(input)?, true)),
                },
                "aspect-ratio" => {
                    let r = parse_ratio_value(input)?;
                    ContainerFeature::AspectRatioRange {
                        min: Some((r, true)),
                        max: Some((r, true)),
                    }
                }
                "min-aspect-ratio" => ContainerFeature::AspectRatioRange {
                    min: Some((parse_ratio_value(input)?, true)),
                    max: None,
                },
                "max-aspect-ratio" => ContainerFeature::AspectRatioRange {
                    min: None,
                    max: Some((parse_ratio_value(input)?, true)),
                },
                "orientation" => {
                    let kw = input.expect_ident().map_err(|_| CssParseError)?;
                    if kw.eq_ignore_ascii_case("portrait") {
                        ContainerFeature::Orientation(ContainerOrientation::Portrait)
                    } else if kw.eq_ignore_ascii_case("landscape") {
                        ContainerFeature::Orientation(ContainerOrientation::Landscape)
                    } else {
                        return Err(CssParseError);
                    }
                }
                _ => return Err(CssParseError),
            };
            input.skip_whitespace();
            if !input.is_exhausted() {
                return Err(CssParseError);
            }
            return Ok(feat);
        }

        // Range form with feature on the left: `width >= 300px` / `aspect-ratio > 1`
        if let Some(axis) = parse_axis_name(&lower) {
            let op = parse_range_op(input)?;
            let rhs = parse_length(input)?;
            input.skip_whitespace();
            if !input.is_exhausted() {
                return Err(CssParseError);
            }
            let (min, max) = match op {
                RangeOp::Gt => (Some((rhs, false)), None),
                RangeOp::Ge => (Some((rhs, true)), None),
                RangeOp::Lt => (None, Some((rhs, false))),
                RangeOp::Le => (None, Some((rhs, true))),
                RangeOp::Eq => (Some((rhs.clone(), true)), Some((rhs, true))),
            };
            return Ok(ContainerFeature::SizeRange { axis, min, max });
        }
        if lower == "aspect-ratio" {
            let op = parse_range_op(input)?;
            let rhs = parse_ratio_value(input)?;
            input.skip_whitespace();
            if !input.is_exhausted() {
                return Err(CssParseError);
            }
            let (min, max) = match op {
                RangeOp::Gt => (Some((rhs, false)), None),
                RangeOp::Ge => (Some((rhs, true)), None),
                RangeOp::Lt => (None, Some((rhs, false))),
                RangeOp::Le => (None, Some((rhs, true))),
                RangeOp::Eq => (Some((rhs, true)), Some((rhs, true))),
            };
            return Ok(ContainerFeature::AspectRatioRange { min, max });
        }
    }

    // 2. Range form with value on the left: `200px <= width` or `200px <= width <= 600px`.
    input.reset(&state);
    if let Ok(lhs_len) =
        input.try_parse(|p| parse_length(p).map_err(|_| p.new_custom_error::<(), ()>(())))
    {
        let op1 = parse_range_op(input)?;
        input.skip_whitespace();
        let name = input.expect_ident_cloned().map_err(|_| CssParseError)?;
        let axis = parse_axis_name(&name).ok_or(CssParseError)?;

        let (mut min, mut max) = match op1 {
            // `lhs < feature`  => feature > lhs
            RangeOp::Lt => (Some((lhs_len, false)), None),
            // `lhs <= feature` => feature >= lhs
            RangeOp::Le => (Some((lhs_len, true)), None),
            // `lhs > feature`  => feature < lhs
            RangeOp::Gt => (None, Some((lhs_len, false))),
            // `lhs >= feature` => feature <= lhs
            RangeOp::Ge => (None, Some((lhs_len, true))),
            RangeOp::Eq => (Some((lhs_len.clone(), true)), Some((lhs_len, true))),
        };

        input.skip_whitespace();
        if !input.is_exhausted() {
            let op2 = parse_range_op(input)?;
            // Per Media Queries 4 §2.4.2, both range operators in a 3-part range must point the same way.
            let same_dir = matches!(
                (op1, op2),
                (RangeOp::Lt | RangeOp::Le, RangeOp::Lt | RangeOp::Le)
                    | (RangeOp::Gt | RangeOp::Ge, RangeOp::Gt | RangeOp::Ge)
            );
            if !same_dir {
                return Err(CssParseError);
            }
            let rhs_len = parse_length(input)?;
            match op2 {
                RangeOp::Lt => max = Some((rhs_len, false)),
                RangeOp::Le => max = Some((rhs_len, true)),
                RangeOp::Gt => min = Some((rhs_len, false)),
                RangeOp::Ge => min = Some((rhs_len, true)),
                RangeOp::Eq => return Err(CssParseError),
            }
            input.skip_whitespace();
            if !input.is_exhausted() {
                return Err(CssParseError);
            }
        }
        return Ok(ContainerFeature::SizeRange { axis, min, max });
    }

    Err(CssParseError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cssparser::ParserInput;

    fn parse_prelude(s: &str) -> ContainerQueryClause {
        let mut input = ParserInput::new(s);
        let mut parser = Parser::new(&mut input);
        parse_container_prelude(&mut parser).unwrap()
    }

    #[test]
    fn parses_and_evaluates_classic_and_range_container_queries() {
        let units = UnitContext::from_fonts(Pt(12.0), Pt(12.0));

        let q1 = parse_prelude("(min-width: 300pt)");
        assert_eq!(q1.name, None);
        assert!(!q1.condition.requires_block_size());
        assert!(q1.condition.evaluate(Pt(300.0), Pt(100.0), units));
        assert!(!q1.condition.evaluate(Pt(299.0), Pt(100.0), units));

        let q2 = parse_prelude("card (200pt <= inline-size < 400pt)");
        assert_eq!(q2.name.as_deref(), Some("card"));
        assert!(!q2.condition.evaluate(Pt(199.0), Pt(100.0), units));
        assert!(q2.condition.evaluate(Pt(200.0), Pt(100.0), units));
        assert!(q2.condition.evaluate(Pt(399.0), Pt(100.0), units));
        assert!(!q2.condition.evaluate(Pt(400.0), Pt(100.0), units));

        let q3 = parse_prelude("(min-width: 200pt) and (not (max-height: 150pt))");
        assert!(q3.condition.requires_block_size());
        assert!(q3.condition.evaluate(Pt(250.0), Pt(200.0), units));
        assert!(!q3.condition.evaluate(Pt(250.0), Pt(120.0), units));

        let q4 = parse_prelude("(orientation: landscape) and (aspect-ratio >= 16 / 9)");
        assert!(q4.condition.requires_block_size());
        assert!(q4.condition.evaluate(Pt(320.0), Pt(180.0), units));
        assert!(!q4.condition.evaluate(Pt(200.0), Pt(180.0), units));
    }

    #[test]
    fn parses_container_properties() {
        let mut i1 = ParserInput::new("card sidebar / inline-size");
        let (names, ct) = parse_container_shorthand(&mut Parser::new(&mut i1)).unwrap();
        assert_eq!(names, vec!["card", "sidebar"]);
        assert_eq!(ct, ContainerType::InlineSize);

        let mut i2 = ParserInput::new("none / size");
        let (names, ct) = parse_container_shorthand(&mut Parser::new(&mut i2)).unwrap();
        assert_eq!(names, Vec::<String>::new());
        assert_eq!(ct, ContainerType::Size);
    }
}
