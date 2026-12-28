//! CSS Properties & Values API Level 1 (`@property` rules and registry).
//!
//! Allows stylesheets (such as Tailwind v4) to register custom properties with an
//! explicit `syntax`, `inherits` flag, and optional `initial-value`.

use std::collections::BTreeMap;

use cssparser::{Parser, ParserInput, Token};

use crate::calc::parse_math_length;
use crate::values::parse_color;
use crate::vars::{parser_contains_var, slice_might_contain_var, slice_raw_value_with_important};

/// A single component inside a CSS `@property` `syntax` definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntaxComponent {
    Length,
    LengthPercentage,
    Number,
    Integer,
    Percentage,
    Color,
    Angle,
    CustomIdent,
    String,
    Url,
    /// A literal keyword identifier (matched ASCII case-insensitively).
    Ident(String),
}

/// Optional list multiplier on a [`SyntaxComponent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyntaxMultiplier {
    #[default]
    Single,
    /// Space-separated list of one or more values (`+`).
    SpaceList,
    /// Comma-separated list of one or more values (`#`).
    CommaList,
}

/// A parsed CSS `@property` `syntax` descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertySyntax {
    /// Universal syntax `"*"`.
    Universal,
    /// One or more `|`-separated syntax alternatives.
    Alternatives(Vec<(SyntaxComponent, SyntaxMultiplier)>),
}

impl PropertySyntax {
    /// Parses a quoted CSS `@property` `syntax` string (e.g. `"<length> | auto"` or `"*"`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed == "*" {
            return Some(Self::Universal);
        }
        if trimmed.is_empty() {
            return None;
        }
        let mut alts = Vec::new();
        for part in trimmed.split('|') {
            let p = part.trim();
            if p.is_empty() {
                return None;
            }
            let (body, mult) = if let Some(stripped) = p.strip_suffix('+') {
                (stripped.trim(), SyntaxMultiplier::SpaceList)
            } else if let Some(stripped) = p.strip_suffix('#') {
                (stripped.trim(), SyntaxMultiplier::CommaList)
            } else {
                (p, SyntaxMultiplier::Single)
            };
            let comp = parse_syntax_component(body)?;
            alts.push((comp, mult));
        }
        if alts.is_empty() {
            None
        } else {
            Some(Self::Alternatives(alts))
        }
    }

    /// Returns `true` if `raw` (after `var()` substitution) matches this syntax.
    #[must_use]
    pub fn matches_value(&self, raw: &str) -> bool {
        match self {
            Self::Universal => true,
            Self::Alternatives(alts) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return false;
                }
                alts.iter()
                    .any(|(comp, mult)| match_alternative(trimmed, comp, *mult))
            }
        }
    }

    /// Returns `true` if `raw` is both computationally independent and matches this syntax.
    #[must_use]
    pub fn validate_initial_value(&self, raw: &str) -> bool {
        if slice_might_contain_var(raw) {
            let mut input = ParserInput::new(raw);
            let mut parser = Parser::new(&mut input);
            if parser_contains_var(&mut parser) {
                return false;
            }
        }
        match self {
            Self::Universal => true,
            Self::Alternatives(alts) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return false;
                }
                if !is_computationally_independent(trimmed, self) {
                    return false;
                }
                alts.iter()
                    .any(|(comp, mult)| match_alternative(trimmed, comp, *mult))
            }
        }
    }
}

fn parse_syntax_component(s: &str) -> Option<SyntaxComponent> {
    if let Some(inner) = s.strip_prefix('<').and_then(|x| x.strip_suffix('>')) {
        match inner {
            "length" => Some(SyntaxComponent::Length),
            "length-percentage" => Some(SyntaxComponent::LengthPercentage),
            "number" => Some(SyntaxComponent::Number),
            "integer" => Some(SyntaxComponent::Integer),
            "percentage" => Some(SyntaxComponent::Percentage),
            "color" => Some(SyntaxComponent::Color),
            "angle" => Some(SyntaxComponent::Angle),
            "custom-ident" => Some(SyntaxComponent::CustomIdent),
            "string" => Some(SyntaxComponent::String),
            "url" => Some(SyntaxComponent::Url),
            _ => None,
        }
    } else if !s.is_empty()
        && !s.contains(char::is_whitespace)
        && !s.contains('<')
        && !s.contains('>')
        && !s.contains('+')
        && !s.contains('#')
        && !s.contains('*')
        && is_valid_css_ident(s)
    {
        Some(SyntaxComponent::Ident(s.to_string()))
    } else {
        None
    }
}

fn is_valid_css_ident(s: &str) -> bool {
    let mut input = ParserInput::new(s);
    let mut parser = Parser::new(&mut input);
    let ok = matches!(parser.next(), Ok(Token::Ident(_)));
    parser.skip_whitespace();
    ok && parser.is_exhausted()
}

fn is_computationally_independent(raw: &str, syntax: &PropertySyntax) -> bool {
    let mut input = ParserInput::new(raw);
    let mut parser = Parser::new(&mut input);
    check_independent_tokens(&mut parser, syntax, 0)
}

fn check_independent_tokens(
    input: &mut Parser<'_, '_>,
    syntax: &PropertySyntax,
    depth: usize,
) -> bool {
    if depth > 32 {
        return false;
    }
    let allows_color = matches!(
        syntax,
        PropertySyntax::Alternatives(alts)
            if alts.iter().any(|(c, _)| matches!(c, SyntaxComponent::Color))
    );
    while let Ok(tok) = input.next() {
        match tok {
            Token::Dimension { unit, .. } => {
                if unit.eq_ignore_ascii_case("em")
                    || unit.eq_ignore_ascii_case("rem")
                    || unit.eq_ignore_ascii_case("ch")
                    || unit.eq_ignore_ascii_case("ex")
                    || unit.eq_ignore_ascii_case("lh")
                    || unit.eq_ignore_ascii_case("rlh")
                    || unit.eq_ignore_ascii_case("vw")
                    || unit.eq_ignore_ascii_case("vh")
                    || unit.eq_ignore_ascii_case("vmin")
                    || unit.eq_ignore_ascii_case("vmax")
                {
                    return false;
                }
            }
            Token::Ident(ident) if allows_color && ident.eq_ignore_ascii_case("currentcolor") => {
                return false;
            }
            Token::Function(name)
                if name.eq_ignore_ascii_case("var")
                    || (allows_color && name.eq_ignore_ascii_case("light-dark")) =>
            {
                return false;
            }
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                let ok = input
                    .parse_nested_block(|nested| {
                        if check_independent_tokens(nested, syntax, depth + 1) {
                            Ok::<(), cssparser::ParseError<'_, ()>>(())
                        } else {
                            Err(nested.new_custom_error(()))
                        }
                    })
                    .is_ok();
                if !ok {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn match_alternative(raw: &str, comp: &SyntaxComponent, mult: SyntaxMultiplier) -> bool {
    let mut input = ParserInput::new(raw);
    let mut parser = Parser::new(&mut input);
    match mult {
        SyntaxMultiplier::Single => {
            if !parse_single_component(&mut parser, comp) {
                return false;
            }
            parser.skip_whitespace();
            parser.is_exhausted()
        }
        SyntaxMultiplier::SpaceList => {
            let mut count = 0_usize;
            loop {
                parser.skip_whitespace();
                if parser.is_exhausted() {
                    return count > 0;
                }
                if !parse_single_component(&mut parser, comp) {
                    return false;
                }
                count += 1;
            }
        }
        SyntaxMultiplier::CommaList => {
            let mut count = 0_usize;
            loop {
                parser.skip_whitespace();
                if parser.is_exhausted() {
                    return count > 0;
                }
                if count > 0 && parser.expect_comma().is_err() {
                    return false;
                }
                parser.skip_whitespace();
                if !parse_single_component(&mut parser, comp) {
                    return false;
                }
                count += 1;
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn parse_single_component(input: &mut Parser<'_, '_>, comp: &SyntaxComponent) -> bool {
    input.skip_whitespace();
    match comp {
        SyntaxComponent::Length => input
            .try_parse(|p| {
                if let Ok(expr) = p.try_parse(parse_math_length) {
                    return if expr.is_percent_free() {
                        Ok::<(), ()>(())
                    } else {
                        Err(())
                    };
                }
                match p.next() {
                    Ok(Token::Dimension { value, unit, .. })
                        if value.is_finite() && is_length_unit(unit) =>
                    {
                        Ok(())
                    }
                    Ok(Token::Number { value, .. }) if *value == 0.0 => Ok(()),
                    _ => Err(()),
                }
            })
            .is_ok(),
        SyntaxComponent::LengthPercentage => input
            .try_parse(|p| {
                if p.try_parse(parse_math_length).is_ok() {
                    return Ok::<(), ()>(());
                }
                match p.next() {
                    Ok(Token::Dimension { value, unit, .. })
                        if value.is_finite() && is_length_unit(unit) =>
                    {
                        Ok(())
                    }
                    Ok(Token::Percentage { unit_value, .. }) if unit_value.is_finite() => Ok(()),
                    Ok(Token::Number { value, .. }) if *value == 0.0 => Ok(()),
                    _ => Err(()),
                }
            })
            .is_ok(),
        SyntaxComponent::Number => input
            .try_parse(|p| match p.next() {
                Ok(Token::Number { value, .. }) if value.is_finite() => Ok::<(), ()>(()),
                _ => Err(()),
            })
            .is_ok(),
        SyntaxComponent::Integer => input
            .try_parse(|p| match p.next() {
                Ok(Token::Number {
                    int_value: Some(_), ..
                }) => Ok::<(), ()>(()),
                _ => Err(()),
            })
            .is_ok(),
        SyntaxComponent::Percentage => input
            .try_parse(|p| match p.next() {
                Ok(Token::Percentage { unit_value, .. }) if unit_value.is_finite() => {
                    Ok::<(), ()>(())
                }
                _ => Err(()),
            })
            .is_ok(),
        SyntaxComponent::Color => input
            .try_parse(|p| {
                let _ = parse_color(p).map_err(|_| ())?;
                Ok::<(), ()>(())
            })
            .is_ok(),
        SyntaxComponent::Angle => input
            .try_parse(|p| match p.next() {
                Ok(Token::Dimension { value, unit, .. })
                    if value.is_finite() && is_angle_unit(unit) =>
                {
                    Ok::<(), ()>(())
                }
                Ok(Token::Number { value, .. }) if *value == 0.0 => Ok(()),
                _ => Err(()),
            })
            .is_ok(),
        SyntaxComponent::CustomIdent => input
            .try_parse(|p| match p.next() {
                Ok(Token::Ident(ident))
                    if !ident.eq_ignore_ascii_case("initial")
                        && !ident.eq_ignore_ascii_case("inherit")
                        && !ident.eq_ignore_ascii_case("unset")
                        && !ident.eq_ignore_ascii_case("revert")
                        && !ident.eq_ignore_ascii_case("default") =>
                {
                    Ok::<(), ()>(())
                }
                _ => Err(()),
            })
            .is_ok(),
        SyntaxComponent::String => input
            .try_parse(|p| match p.next() {
                Ok(Token::QuotedString(_)) => Ok::<(), ()>(()),
                _ => Err(()),
            })
            .is_ok(),
        SyntaxComponent::Url => input
            .try_parse(|p| match p.next() {
                Ok(Token::UnquotedUrl(_)) => Ok::<(), ()>(()),
                Ok(Token::Function(name)) if name.eq_ignore_ascii_case("url") => p
                    .parse_nested_block(|nested| {
                        match nested.next() {
                            Ok(Token::QuotedString(_)) => {}
                            _ => return Err(nested.new_custom_error(())),
                        }
                        nested.skip_whitespace();
                        if nested.is_exhausted() {
                            Ok::<(), cssparser::ParseError<'_, ()>>(())
                        } else {
                            Err(nested.new_custom_error(()))
                        }
                    })
                    .map_err(|_| ()),
                _ => Err(()),
            })
            .is_ok(),
        SyntaxComponent::Ident(expected) => input
            .try_parse(|p| match p.next() {
                Ok(Token::Ident(ident)) if ident.eq_ignore_ascii_case(expected) => Ok::<(), ()>(()),
                _ => Err(()),
            })
            .is_ok(),
    }
}

fn is_length_unit(unit: &str) -> bool {
    unit.eq_ignore_ascii_case("pt")
        || unit.eq_ignore_ascii_case("px")
        || unit.eq_ignore_ascii_case("mm")
        || unit.eq_ignore_ascii_case("cm")
        || unit.eq_ignore_ascii_case("in")
        || unit.eq_ignore_ascii_case("pc")
        || unit.eq_ignore_ascii_case("q")
        || unit.eq_ignore_ascii_case("em")
        || unit.eq_ignore_ascii_case("rem")
        || unit.eq_ignore_ascii_case("ch")
        || unit.eq_ignore_ascii_case("ex")
        || unit.eq_ignore_ascii_case("lh")
        || unit.eq_ignore_ascii_case("rlh")
        || unit.eq_ignore_ascii_case("vw")
        || unit.eq_ignore_ascii_case("vh")
        || unit.eq_ignore_ascii_case("vmin")
        || unit.eq_ignore_ascii_case("vmax")
}

fn is_angle_unit(unit: &str) -> bool {
    unit.eq_ignore_ascii_case("deg")
        || unit.eq_ignore_ascii_case("rad")
        || unit.eq_ignore_ascii_case("grad")
        || unit.eq_ignore_ascii_case("turn")
}

/// A parsed `@property --name { ... }` rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyRule {
    pub name: String,
    pub syntax: PropertySyntax,
    pub inherits: bool,
    pub initial_value: Option<String>,
}

/// Registered property metadata stored in [`PropertyRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredProperty {
    pub syntax: PropertySyntax,
    pub inherits: bool,
    pub initial_value: Option<String>,
}

/// Deterministic registry of active `@property` rules, keyed by property name (`--*`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PropertyRegistry {
    entries: BTreeMap<String, RegisteredProperty>,
}

impl PropertyRegistry {
    /// Builds a registry from parsed `@property` rules (last valid rule wins).
    #[must_use]
    pub fn from_rules(rules: &[PropertyRule]) -> Self {
        let mut entries = BTreeMap::new();
        for rule in rules {
            entries.insert(
                rule.name.clone(),
                RegisteredProperty {
                    syntax: rule.syntax.clone(),
                    inherits: rule.inherits,
                    initial_value: rule.initial_value.clone(),
                },
            );
        }
        Self { entries }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&RegisteredProperty> {
        self.entries.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &RegisteredProperty)> {
        self.entries.iter()
    }
}

/// Skips tokens in `input` until the next top-level `;` or EOF.
fn skip_to_semicolon(input: &mut Parser<'_, '_>) {
    while let Ok(tok) = input.next() {
        if matches!(tok, Token::Semicolon) {
            break;
        }
    }
}

/// Reads the raw value slice of a single `@property` descriptor up to (excluding) `;`.
fn read_descriptor_value<'i>(input: &mut Parser<'i, '_>) -> &'i str {
    input.skip_whitespace();
    let val_start = input.position();
    let val_end = loop {
        let before = input.position();
        let Ok(tok) = input.next().cloned() else {
            break input.position();
        };
        match tok {
            Token::Semicolon => break before,
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                let _ = input.parse_nested_block(|nested| {
                    while nested.next().is_ok() {}
                    Ok::<(), cssparser::ParseError<'_, ()>>(())
                });
            }
            _ => {}
        }
    };
    input.slice(val_start..val_end).trim()
}

/// Parses a single `@property` descriptor value into the accumulator fields,
/// ignoring invalid or `!important` declarations without clobbering earlier valid values.
fn apply_property_descriptor(
    desc_name: &str,
    val_raw: &str,
    syntax: &mut Option<PropertySyntax>,
    inherits: &mut Option<bool>,
    initial_value: &mut Option<String>,
) {
    if desc_name.eq_ignore_ascii_case("syntax") {
        let mut si = ParserInput::new(val_raw);
        let mut sp = Parser::new(&mut si);
        let parsed = match sp.next() {
            Ok(Token::QuotedString(s)) => {
                let s = s.to_string();
                sp.skip_whitespace();
                if sp.is_exhausted() {
                    PropertySyntax::parse(&s)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(s) = parsed {
            *syntax = Some(s);
        }
    } else if desc_name.eq_ignore_ascii_case("inherits") {
        let mut si = ParserInput::new(val_raw);
        let mut sp = Parser::new(&mut si);
        let parsed = match sp.next() {
            Ok(Token::Ident(kw)) if kw.eq_ignore_ascii_case("true") => Some(true),
            Ok(Token::Ident(kw)) if kw.eq_ignore_ascii_case("false") => Some(false),
            _ => None,
        };
        sp.skip_whitespace();
        if sp.is_exhausted()
            && let Some(b) = parsed
        {
            *inherits = Some(b);
        }
    } else if desc_name.eq_ignore_ascii_case("initial-value") {
        *initial_value = Some(val_raw.to_string());
    }
}

/// Parses the body of an `@property --name { ... }` rule.
///
/// Returns `None` if any required descriptor is missing/invalid or if `initial-value`
/// fails computational independence or syntax validation.
#[must_use]
pub(crate) fn parse_property_block(
    name: String,
    input: &mut Parser<'_, '_>,
) -> Option<PropertyRule> {
    if !name.starts_with("--") || name.len() <= 2 {
        return None;
    }

    let mut syntax: Option<PropertySyntax> = None;
    let mut inherits: Option<bool> = None;
    let mut initial_value: Option<String> = None;

    while !input.is_exhausted() {
        input.skip_whitespace();
        let Ok(Token::Ident(desc_name)) = input.next().cloned() else {
            skip_to_semicolon(input);
            continue;
        };
        input.skip_whitespace();
        if input.expect_colon().is_err() {
            skip_to_semicolon(input);
            continue;
        }
        let val_slice = read_descriptor_value(input);
        let mut vi = ParserInput::new(val_slice);
        let mut vp = Parser::new(&mut vi);
        let (clean_raw, is_important) = slice_raw_value_with_important(&mut vp);
        if is_important {
            // Descriptors in `@property` do not accept `!important`; ignore the declaration.
            continue;
        }
        apply_property_descriptor(
            &desc_name,
            clean_raw,
            &mut syntax,
            &mut inherits,
            &mut initial_value,
        );
    }

    let syntax = syntax?;
    let inherits = inherits?;

    match &syntax {
        PropertySyntax::Universal => {
            if let Some(ref init) = initial_value
                && !syntax.validate_initial_value(init)
            {
                return None;
            }
        }
        PropertySyntax::Alternatives(_) => {
            let init = initial_value.as_deref()?;
            if !syntax.validate_initial_value(init) {
                return None;
            }
        }
    }

    Some(PropertyRule {
        name,
        syntax,
        inherits,
        initial_value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_property_with_comments_and_ignores_important() {
        let sheet = crate::parse_stylesheet(
            r#"
            @property --gap {
                syntax: /* c */ "<length>" /* c */;
                inherits: /* c */ true /* c */;
                initial-value: 8px /* c */;
            }
            @property --bad-init {
                syntax: "<length>";
                inherits: false;
                initial-value: 10px !important;
            }
            @property --bad-syntax {
                syntax: "<length>" !important;
                inherits: false;
                initial-value: 10px;
            }
            @property --bad-inherits {
                syntax: "<length>";
                inherits: true !important;
                initial-value: 10px;
            }
            @property --override-ignored {
                syntax: "<length>";
                inherits: false;
                initial-value: 4px;
                initial-value: 20px !important;
            }
            "#,
        );
        let reg = PropertyRegistry::from_rules(&sheet.properties);
        assert_eq!(reg.len(), 2);
        let gap = reg.get("--gap").unwrap();
        assert!(gap.inherits);
        assert_eq!(gap.initial_value.as_deref(), Some("8px"));
        assert!(gap.syntax.validate_initial_value("8px"));

        let ov = reg.get("--override-ignored").unwrap();
        assert_eq!(ov.initial_value.as_deref(), Some("4px"));
        assert!(reg.get("--bad-init").is_none());
        assert!(reg.get("--bad-syntax").is_none());
        assert!(reg.get("--bad-inherits").is_none());
    }

    #[test]
    fn validates_syntax_alternations_multipliers_and_independence() {
        let syn = PropertySyntax::parse("<length> | auto").unwrap();
        assert!(syn.matches_value("12pt"));
        assert!(syn.matches_value("auto"));
        assert!(!syn.matches_value("10%"));
        assert!(!syn.validate_initial_value("2em"));
        assert!(!syn.validate_initial_value("var(--x)"));

        let list = PropertySyntax::parse("<color>#").unwrap();
        assert!(list.matches_value("red, blue, #0f0"));
        assert!(!list.matches_value("red blue"));
        assert!(!list.validate_initial_value("currentColor"));
    }

    #[test]
    fn invalid_duplicate_descriptors_do_not_clobber_earlier_valid_values() {
        let sheet = crate::parse_stylesheet(
            r#"
            @property --keep {
                syntax: "<length>";
                syntax: "<invalid-unknown>";
                syntax: not-a-string;
                inherits: true;
                inherits: maybe;
                inherits: true extra;
                initial-value: 12pt;
            }
            "#,
        );
        let reg = PropertyRegistry::from_rules(&sheet.properties);
        let prop = reg.get("--keep").unwrap();
        assert_eq!(prop.syntax, PropertySyntax::parse("<length>").unwrap());
        assert!(prop.inherits);
        assert_eq!(prop.initial_value.as_deref(), Some("12pt"));
    }
}
