//! CSS Custom Properties (`--*`) and `var()` substitution (CSS Variables Level 1).
//!
//! Provides fast-path detection of `var()` tokens, raw declaration capture with
//! trailing `!important` extraction, and cycle-safe / size-bounded recursive
//! variable substitution.

use std::collections::HashMap;

use cssparser::{Parser, ParserInput, Token};

/// Maximum recursion depth for nested `var()` expansion.
const MAX_VAR_DEPTH: usize = 32;
/// Maximum byte size of a single expanded declaration value (defends against billion-laughs).
const MAX_EXPANDED_BYTES: usize = 16 * 1024;

/// Collects all `--*` custom property names directly referenced by `var(--name ...)` inside `raw`.
pub(crate) fn collect_var_refs(raw: &str, out: &mut Vec<String>) {
    if !slice_might_contain_var(raw) {
        return;
    }
    let mut input = ParserInput::new(raw);
    let mut parser = Parser::new(&mut input);
    scan_var_refs(&mut parser, 0, out);
}

fn scan_var_refs(input: &mut Parser<'_, '_>, depth: usize, out: &mut Vec<String>) {
    if depth >= MAX_VAR_DEPTH {
        while input.next().is_ok() {}
        return;
    }
    while let Ok(token) = input.next() {
        match token {
            Token::Function(name) if name.eq_ignore_ascii_case("var") => {
                let _ = input.parse_nested_block(|args| {
                    args.skip_whitespace();
                    if let Ok(Token::Ident(ident)) = args.next()
                        && ident.starts_with("--")
                    {
                        out.push(ident.to_string());
                    }
                    // Also scan fallback tokens for nested `var(...)`.
                    scan_var_refs(args, depth + 1, out);
                    Ok::<(), cssparser::ParseError<'_, ()>>(())
                });
            }
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                let _ = input.parse_nested_block(|nested| {
                    scan_var_refs(nested, depth + 1, out);
                    Ok::<(), cssparser::ParseError<'_, ()>>(())
                });
            }
            _ => {}
        }
    }
}

/// Fast ASCII case-insensitive check for `"var("` in a raw CSS slice.
#[must_use]
pub(crate) fn slice_might_contain_var(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() < 4 {
        return false;
    }
    bytes.windows(4).any(|w| {
        (w[0] == b'v' || w[0] == b'V')
            && (w[1] == b'a' || w[1] == b'A')
            && (w[2] == b'r' || w[2] == b'R')
            && w[3] == b'('
    })
}

/// Checks whether the remaining tokens in `input` contain an actual CSS `var(...)`
/// function token (ignoring quoted strings and comments), restoring `input`'s state.
#[must_use]
pub(crate) fn parser_contains_var(input: &mut Parser<'_, '_>) -> bool {
    let state = input.state();
    let found = scan_parser_for_var(input, 0);
    input.reset(&state);
    found
}

fn scan_parser_for_var(input: &mut Parser<'_, '_>, depth: usize) -> bool {
    if depth >= MAX_VAR_DEPTH {
        while input.next().is_ok() {}
        return false;
    }
    let mut found = false;
    while let Ok(token) = input.next() {
        if found {
            continue;
        }
        match token {
            Token::Function(name) if name.eq_ignore_ascii_case("var") => {
                found = true;
            }
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                let nested_found = input
                    .parse_nested_block(|nested| {
                        Ok::<bool, cssparser::ParseError<'_, ()>>(scan_parser_for_var(
                            nested,
                            depth + 1,
                        ))
                    })
                    .unwrap_or(false);
                if nested_found {
                    found = true;
                }
            }
            _ => {}
        }
    }
    found
}

/// Consumes the remainder of a CSS declaration value as a borrowed slice, returning
/// `(raw_value, important)`.
///
/// Strips a trailing top-level `!important` flag if present while preserving all
/// original tokens, comments/whitespace structure, and nested blocks.
#[must_use]
pub(crate) fn slice_raw_value_with_important<'i>(input: &mut Parser<'i, '_>) -> (&'i str, bool) {
    input.skip_whitespace();
    let start = input.position();
    let mut last_bang_pos: Option<cssparser::SourcePosition> = None;
    let mut is_important = false;

    loop {
        input.skip_whitespace();
        let before = input.position();
        let Ok(token) = input.next().cloned() else {
            break;
        };
        match token {
            Token::Delim('!') => {
                let after_bang = input.state();
                if input
                    .try_parse(|p| {
                        p.expect_ident_matching("important")?;
                        p.skip_whitespace();
                        if p.is_exhausted() {
                            Ok(())
                        } else {
                            Err(p.new_custom_error::<_, ()>(()))
                        }
                    })
                    .is_ok()
                {
                    last_bang_pos = Some(before);
                    is_important = true;
                    break;
                }
                input.reset(&after_bang);
            }
            Token::Function(_)
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock
            | Token::CurlyBracketBlock => {
                // Consume the balanced block so the next iteration's `before`
                // points past the closing delimiter rather than inside the block.
                let _ = input.parse_nested_block(|nested| {
                    while nested.next().is_ok() {}
                    Ok::<(), cssparser::ParseError<'_, ()>>(())
                });
            }
            _ => {}
        }
    }

    let end = last_bang_pos.unwrap_or_else(|| input.position());
    (input.slice(start..end).trim(), is_important)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpandError {
    /// Non-cyclic failure (undefined variable, malformed `var()`, depth/size limit).
    Invalid,
    /// Active cycle hitting `visiting[root_idx]`. Frames strictly inside the cycle
    /// (`my_idx > root_idx`) must NOT evaluate their own fallbacks and must propagate
    /// `Cycle(root_idx)` up to the cycle root, making every cyclic variable guaranteed-invalid.
    Cycle(usize),
}

/// Substitutes all `var(--name [, fallback])` references in `raw` using `vars`.
///
/// Returns `None` if any required variable is undefined, cyclic without fallback,
/// malformed, or exceeds recursion/size limits (meaning the declaration is invalid
/// at computed-value time per CSS Variables Level 1).
#[must_use]
pub(crate) fn substitute_vars(raw: &str, vars: &HashMap<String, String>) -> Option<String> {
    if !slice_might_contain_var(raw) {
        return Some(raw.to_string());
    }
    let mut visiting = Vec::new();
    let mut out = String::with_capacity(raw.len());
    expand_slice(raw, vars, &mut visiting, 0, &mut out).ok()?;
    Some(out)
}

fn expand_slice(
    raw: &str,
    vars: &HashMap<String, String>,
    visiting: &mut Vec<String>,
    depth: usize,
    out: &mut String,
) -> Result<(), ExpandError> {
    if depth >= MAX_VAR_DEPTH {
        return Err(ExpandError::Invalid);
    }
    if !slice_might_contain_var(raw) {
        return push_bounded(out, raw).ok_or(ExpandError::Invalid);
    }

    let mut input = ParserInput::new(raw);
    let mut parser = Parser::new(&mut input);
    let mut copied_until = parser.position();

    loop {
        let before = parser.position();
        let Ok(token) = parser.next_including_whitespace_and_comments().cloned() else {
            break;
        };

        match token {
            Token::Function(ref name) if name.eq_ignore_ascii_case("var") => {
                // Flush everything before this `var(...)`.
                push_bounded(out, parser.slice(copied_until..before))
                    .ok_or(ExpandError::Invalid)?;

                let var_result: Result<(String, Option<&str>), cssparser::ParseError<'_, ()>> =
                    parser.parse_nested_block(|args| {
                        args.skip_whitespace();
                        let prop_name = match args.next() {
                            Ok(Token::Ident(ident)) if ident.starts_with("--") => ident.to_string(),
                            _ => return Err(args.new_custom_error(())),
                        };
                        args.skip_whitespace();
                        let fallback = if args.try_parse(Parser::expect_comma).is_ok() {
                            let fb_start = args.position();
                            while args.next_including_whitespace_and_comments().is_ok() {}
                            Some(args.slice_from(fb_start))
                        } else if args.is_exhausted() {
                            None
                        } else {
                            return Err(args.new_custom_error(()));
                        };
                        Ok((prop_name, fallback))
                    });

                let (prop_name, fallback) = var_result.map_err(|_| ExpandError::Invalid)?;
                expand_var_call(&prop_name, fallback, vars, visiting, depth, out)?;
                copied_until = parser.position();
            }
            Token::Function(_) => {
                // Check if this non-var function (e.g. `calc(...)`, `rgb(...)`) contains `var(`.
                let after_open = parser.position();
                let inner_opt: Option<&str> = parser
                    .parse_nested_block(|nested| {
                        let inner_start = nested.position();
                        while nested.next_including_whitespace_and_comments().is_ok() {}
                        Ok::<_, cssparser::ParseError<'_, ()>>(nested.slice_from(inner_start))
                    })
                    .ok();
                if let Some(inner_raw) = inner_opt
                    && slice_might_contain_var(inner_raw)
                {
                    push_bounded(out, parser.slice(copied_until..before))
                        .ok_or(ExpandError::Invalid)?;
                    push_bounded(out, parser.slice(before..after_open))
                        .ok_or(ExpandError::Invalid)?;
                    expand_slice(inner_raw, vars, visiting, depth + 1, out)?;
                    push_bounded(out, ")").ok_or(ExpandError::Invalid)?;
                    copied_until = parser.position();
                }
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                let (open_ch, close_ch) = match token {
                    Token::ParenthesisBlock => ("(", ")"),
                    Token::SquareBracketBlock => ("[", "]"),
                    Token::CurlyBracketBlock => ("{", "}"),
                    _ => unreachable!(),
                };
                let inner_opt: Option<&str> = parser
                    .parse_nested_block(|nested| {
                        let inner_start = nested.position();
                        while nested.next_including_whitespace_and_comments().is_ok() {}
                        Ok::<_, cssparser::ParseError<'_, ()>>(nested.slice_from(inner_start))
                    })
                    .ok();
                if let Some(inner_raw) = inner_opt
                    && slice_might_contain_var(inner_raw)
                {
                    push_bounded(out, parser.slice(copied_until..before))
                        .ok_or(ExpandError::Invalid)?;
                    push_bounded(out, open_ch).ok_or(ExpandError::Invalid)?;
                    expand_slice(inner_raw, vars, visiting, depth + 1, out)?;
                    push_bounded(out, close_ch).ok_or(ExpandError::Invalid)?;
                    copied_until = parser.position();
                }
            }
            _ => {}
        }
    }

    push_bounded(out, parser.slice_from(copied_until)).ok_or(ExpandError::Invalid)
}

fn expand_var_call(
    prop_name: &str,
    fallback: Option<&str>,
    vars: &HashMap<String, String>,
    visiting: &mut Vec<String>,
    depth: usize,
    out: &mut String,
) -> Result<(), ExpandError> {
    if let Some(cycle_idx) = visiting.iter().position(|v| v == prop_name) {
        return Err(ExpandError::Cycle(cycle_idx));
    }

    if let Some(value) = vars.get(prop_name) {
        let my_idx = visiting.len();
        visiting.push(prop_name.to_string());
        let checkpoint = out.len();
        let res = expand_slice(value, vars, visiting, depth + 1, out);
        visiting.pop();
        match res {
            Ok(()) => return Ok(()),
            Err(ExpandError::Cycle(root_idx)) => {
                out.truncate(checkpoint);
                if root_idx < my_idx {
                    // Strictly inside the cycle: do NOT fall back; propagate so every
                    // variable participating in the cycle becomes guaranteed-invalid.
                    return Err(ExpandError::Cycle(root_idx));
                }
                // `root_idx == my_idx`: this cyclic variable itself is guaranteed-invalid;
                // a non-cyclic caller may still use its own fallback.
            }
            Err(ExpandError::Invalid) => {
                // Referenced variable failed non-cyclically (e.g. undefined nested var);
                // roll back partial output and try fallback.
                out.truncate(checkpoint);
            }
        }
    }

    if let Some(fb) = fallback {
        expand_slice(fb.trim(), vars, visiting, depth + 1, out)
    } else {
        Err(ExpandError::Invalid)
    }
}

fn push_bounded(out: &mut String, s: &str) -> Option<()> {
    if out.len().saturating_add(s.len()) > MAX_EXPANDED_BYTES {
        return None;
    }
    out.push_str(s);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_direct_nested_and_fallback_vars() {
        let mut vars = HashMap::new();
        vars.insert("--primary".to_string(), "#2563eb".to_string());
        vars.insert("--space".to_string(), "8pt".to_string());
        vars.insert("--double".to_string(), "calc(var(--space) * 2)".to_string());

        assert_eq!(
            substitute_vars("var(--primary)", &vars).as_deref(),
            Some("#2563eb")
        );
        assert_eq!(
            substitute_vars("1px solid var(--primary)", &vars).as_deref(),
            Some("1px solid #2563eb")
        );
        assert_eq!(
            substitute_vars("var(--double)", &vars).as_deref(),
            Some("calc(8pt * 2)")
        );
        assert_eq!(
            substitute_vars("var(--missing, \"Inter\", sans-serif)", &vars).as_deref(),
            Some("\"Inter\", sans-serif")
        );
        assert_eq!(
            substitute_vars("var(--missing, var(--primary))", &vars).as_deref(),
            Some("#2563eb")
        );
        assert!(substitute_vars("var(--missing)", &vars).is_none());
    }

    #[test]
    fn breaks_cycles_and_bounds_billion_laughs() {
        let mut cyclic = HashMap::new();
        cyclic.insert("--a".to_string(), "var(--b)".to_string());
        cyclic.insert("--b".to_string(), "var(--a)".to_string());
        assert!(substitute_vars("var(--a)", &cyclic).is_none());
        assert_eq!(
            substitute_vars("var(--a, 12pt)", &cyclic).as_deref(),
            Some("12pt")
        );

        // Indirect cycle with fallbacks inside the cycle: both `--a` and `--b`
        // are guaranteed-invalid (inner fallbacks MUST NOT break the cycle).
        let mut cyclic_fb = HashMap::new();
        cyclic_fb.insert("--a".to_string(), "var(--b, 1pt)".to_string());
        cyclic_fb.insert("--b".to_string(), "var(--a, 2pt)".to_string());
        cyclic_fb.insert("--c".to_string(), "var(--a, 12pt)".to_string());
        assert!(substitute_vars("var(--a)", &cyclic_fb).is_none());
        assert!(substitute_vars("var(--b)", &cyclic_fb).is_none());
        assert_eq!(
            substitute_vars("var(--a, 12pt)", &cyclic_fb).as_deref(),
            Some("12pt")
        );
        assert_eq!(
            substitute_vars("var(--c)", &cyclic_fb).as_deref(),
            Some("12pt")
        );

        // Direct self-cycle with inner fallback.
        let mut self_cycle = HashMap::new();
        self_cycle.insert("--self".to_string(), "var(--self, 99pt)".to_string());
        assert!(substitute_vars("var(--self)", &self_cycle).is_none());
        assert_eq!(
            substitute_vars("var(--self, 5pt)", &self_cycle).as_deref(),
            Some("5pt")
        );

        let mut bomb = HashMap::new();
        bomb.insert("--v0".to_string(), "10pt 10pt 10pt 10pt".to_string());
        for i in 1..=20 {
            let prev = format!("--v{}", i - 1);
            bomb.insert(format!("--v{i}"), format!("var({prev}) var({prev})"));
        }
        assert!(substitute_vars("var(--v20)", &bomb).is_none());
    }
}
