//! CSS Counter Styles Level 3 (`@counter-style` + predefined international styles).

use std::collections::{BTreeMap, HashMap};

use cssparser::{BasicParseErrorKind, ParseError, Parser, Token};

/// Maximum recursion depth for `extends` / `fallback` chains to guard against cycles.
const MAX_CHAIN_DEPTH: usize = 16;
/// Maximum symbol repetition length for `symbolic` counter style (prevents OOM on huge integers).
const MAX_SYMBOLIC_LEN: usize = 128;

/// CSS Counter Styles Level 3 `system` descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CounterSystem {
    Cyclic,
    Numeric,
    Alphabetic,
    #[default]
    Symbolic,
    Additive,
    Fixed {
        first_symbol_value: i32,
    },
    Extends(String),
}

/// CSS Counter Styles Level 3 `range` descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CounterRange {
    #[default]
    Auto,
    Bounds(Vec<(Option<i32>, Option<i32>)>),
}

impl CounterRange {
    #[must_use]
    pub fn contains(&self, value: i32, system: &CounterSystem) -> bool {
        match self {
            Self::Auto => match system {
                CounterSystem::Alphabetic | CounterSystem::Symbolic => value >= 1,
                CounterSystem::Additive => value >= 0,
                CounterSystem::Cyclic
                | CounterSystem::Numeric
                | CounterSystem::Fixed { .. }
                | CounterSystem::Extends(_) => true,
            },
            Self::Bounds(ranges) => ranges.iter().any(|&(lo, hi)| {
                let ge_lo = lo.is_none_or(|l| value >= l);
                let le_hi = hi.is_none_or(|h| value <= h);
                ge_lo && le_hi
            }),
        }
    }
}

/// CSS Counter Styles Level 3 `negative` descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterNegative {
    pub prefix: String,
    pub suffix: String,
}

impl Default for CounterNegative {
    fn default() -> Self {
        Self {
            prefix: "-".to_string(),
            suffix: String::new(),
        }
    }
}

/// CSS Counter Styles Level 3 `pad` descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CounterPad {
    pub min_length: usize,
    pub symbol: String,
}

/// A parsed `@counter-style <name> { ... }` rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterStyleRule {
    pub name: String,
    pub system: CounterSystem,
    pub system_specified: bool,
    pub symbols: Vec<String>,
    pub additive_symbols: Vec<(i32, String)>,
    pub negative: Option<CounterNegative>,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
    pub range: Option<CounterRange>,
    pub pad: Option<CounterPad>,
    pub fallback: Option<String>,
    /// Optional cascade layer path (`None` = unlayered).
    pub layer: Option<String>,
}

impl CounterStyleRule {
    #[must_use]
    pub fn new(name: String) -> Self {
        Self {
            name,
            system: CounterSystem::Symbolic,
            system_specified: false,
            symbols: Vec::new(),
            additive_symbols: Vec::new(),
            negative: None,
            prefix: None,
            suffix: None,
            range: None,
            pad: None,
            fallback: None,
            layer: None,
        }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        if is_forbidden_counter_style_name(&self.name) {
            return false;
        }
        match &self.system {
            CounterSystem::Cyclic | CounterSystem::Symbolic | CounterSystem::Fixed { .. } => {
                !self.symbols.is_empty()
            }
            CounterSystem::Numeric | CounterSystem::Alphabetic => self.symbols.len() >= 2,
            CounterSystem::Additive => {
                if self.additive_symbols.is_empty() {
                    return false;
                }
                // Weights must be non-negative and strictly decreasing per CSS Counter Styles L3 §3.1.6.
                let mut prev: Option<i32> = None;
                for &(w, _) in &self.additive_symbols {
                    if w < 0 {
                        return false;
                    }
                    if let Some(p) = prev
                        && w >= p
                    {
                        return false;
                    }
                    prev = Some(w);
                }
                true
            }
            CounterSystem::Extends(_) => {
                self.symbols.is_empty() && self.additive_symbols.is_empty()
            }
        }
    }
}

/// Resolved `@counter-style` registry stored on [`crate::StyleTree`].
///
/// Uses `BTreeMap` for strictly deterministic ordering and lookup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CounterStyleRegistry {
    rules: BTreeMap<String, CounterStyleRule>,
}

impl CounterStyleRegistry {
    /// Builds a registry from parsed `@counter-style` rules respecting CSS Cascade 5 `@layer` ranks
    /// (unlayered > higher layer rank > lower layer rank; last-wins within a rank).
    #[must_use]
    pub fn from_rules(rules: &[CounterStyleRule], layer_ranks: &HashMap<String, usize>) -> Self {
        let mut indexed: Vec<(usize, usize, &CounterStyleRule)> = rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.is_valid())
            .map(|(src_idx, r)| {
                let rank = match r.layer.as_deref() {
                    None => usize::MAX,
                    Some(name) => layer_ranks.get(name).copied().unwrap_or(usize::MAX - 1),
                };
                (rank, src_idx, r)
            })
            .collect();
        indexed.sort_by_key(|&(rank, src_idx, _)| (rank, src_idx));

        let mut map = BTreeMap::new();
        for (_, _, rule) in indexed {
            map.insert(rule.name.to_ascii_lowercase(), rule.clone());
        }
        Self { rules: map }
    }

    /// Inserts or replaces a single rule (used by tests and dynamic registration).
    pub fn insert(&mut self, rule: CounterStyleRule) {
        if rule.is_valid() {
            self.rules.insert(rule.name.to_ascii_lowercase(), rule);
        }
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&CounterStyleRule> {
        self.rules.get(&name.to_ascii_lowercase())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Formats a counter representation **without** prefix/suffix (used by `counter()` / `counters()`).
    #[must_use]
    pub fn format_value(&self, name: &str, value: i32) -> String {
        if self.rules.is_empty() {
            return format_predefined_only(name, value, false);
        }
        let mut visited = Vec::new();
        self.format_inner(name, value, false, &mut visited, 0)
    }

    /// Formats a list marker **with** prefix + representation + suffix (used by `list-style-type`).
    #[must_use]
    pub fn format_marker(&self, name: &str, value: i32) -> String {
        if self.rules.is_empty() {
            return format_predefined_only(name, value, true);
        }
        let mut visited = Vec::new();
        self.format_inner(name, value, true, &mut visited, 0)
    }

    fn format_inner(
        &self,
        name: &str,
        value: i32,
        include_affixes: bool,
        visited: &mut Vec<String>,
        depth: usize,
    ) -> String {
        let key = ascii_lowercase_cow(name);
        if depth >= MAX_CHAIN_DEPTH || visited.iter().any(|v| v == key.as_ref()) {
            return if include_affixes {
                format!("{value}. ")
            } else {
                value.to_string()
            };
        }

        if let Some(rule) = self.rules.get(key.as_ref()) {
            visited.push(key.into_owned());
            let resolved = self.resolve_effective_rule(rule, 0);
            if !resolved.range_contains(value) {
                let fb = resolved.fallback.unwrap_or("decimal");
                return self.format_inner(fb, value, include_affixes, visited, depth + 1);
            }
            let repr_opt = generate_representation(&resolved, value);
            if let Some(mut repr) = repr_opt {
                if let Some((min_length, symbol)) = resolved.pad {
                    let uses_negative = matches!(
                        resolved.system,
                        ResolvedSystem::Numeric | ResolvedSystem::Additive
                    );
                    repr = apply_pad(
                        repr,
                        min_length,
                        symbol,
                        uses_negative && value < 0,
                        resolved.negative,
                    );
                }
                if include_affixes {
                    let prefix = resolved.prefix.unwrap_or("");
                    let suffix = resolved.suffix.unwrap_or(". ");
                    return format!("{prefix}{repr}{suffix}");
                }
                return repr;
            }
            let fb = resolved.fallback.unwrap_or("decimal");
            return self.format_inner(fb, value, include_affixes, visited, depth + 1);
        }

        // Fall back to predefined W3C CSS Counter Styles Level 3 built-ins.
        format_predefined_only(key.as_ref(), value, include_affixes)
    }

    fn resolve_effective_rule<'a>(
        &'a self,
        rule: &'a CounterStyleRule,
        depth: usize,
    ) -> ResolvedRuleRef<'a> {
        if depth >= MAX_CHAIN_DEPTH {
            return ResolvedRuleRef::decimal();
        }
        if let CounterSystem::Extends(base_name) = &rule.system {
            let base_key = ascii_lowercase_cow(base_name);
            let base = if let Some(base_rule) = self.rules.get(base_key.as_ref()) {
                self.resolve_effective_rule(base_rule, depth + 1)
            } else {
                predefined_rule(base_key.as_ref()).unwrap_or_else(ResolvedRuleRef::decimal)
            };
            return ResolvedRuleRef {
                system: base.system,
                symbols: base.symbols,
                additive_symbols: base.additive_symbols,
                negative: rule.negative.as_ref().or(base.negative),
                prefix: rule.prefix.as_deref().or(base.prefix),
                suffix: rule.suffix.as_deref().or(base.suffix),
                range: rule.range.as_ref().map(RangeRef::Borrowed).or(base.range),
                pad: rule
                    .pad
                    .as_ref()
                    .map(|p| (p.min_length, p.symbol.as_str()))
                    .or(base.pad),
                fallback: rule.fallback.as_deref().or(base.fallback),
            };
        }
        ResolvedRuleRef {
            system: ResolvedSystem::from_counter_system(&rule.system),
            symbols: SymbolSlice::Owned(&rule.symbols),
            additive_symbols: AdditiveSlice::Owned(&rule.additive_symbols),
            negative: rule.negative.as_ref(),
            prefix: rule.prefix.as_deref(),
            suffix: rule.suffix.as_deref(),
            range: rule.range.as_ref().map(RangeRef::Borrowed),
            pad: rule.pad.as_ref().map(|p| (p.min_length, p.symbol.as_str())),
            fallback: rule.fallback.as_deref(),
        }
    }
}

fn ascii_lowercase_cow(s: &str) -> std::borrow::Cow<'_, str> {
    if s.bytes().all(|b| !b.is_ascii_uppercase()) {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Owned(s.to_ascii_lowercase())
    }
}

fn format_predefined_only(name: &str, value: i32, include_affixes: bool) -> String {
    if let Some((repr, prefix, suffix)) = format_predefined(name, value) {
        if include_affixes {
            format!("{prefix}{repr}{suffix}")
        } else {
            repr
        }
    } else if include_affixes {
        format!("{value}. ")
    } else {
        value.to_string()
    }
}

#[derive(Debug, Clone, Copy)]
enum ResolvedSystem {
    Cyclic,
    Numeric,
    Alphabetic,
    Symbolic,
    Additive,
    Fixed { first_symbol_value: i32 },
}

impl ResolvedSystem {
    fn from_counter_system(sys: &CounterSystem) -> Self {
        match sys {
            CounterSystem::Cyclic => Self::Cyclic,
            CounterSystem::Numeric | CounterSystem::Extends(_) => Self::Numeric,
            CounterSystem::Alphabetic => Self::Alphabetic,
            CounterSystem::Symbolic => Self::Symbolic,
            CounterSystem::Additive => Self::Additive,
            CounterSystem::Fixed { first_symbol_value } => Self::Fixed {
                first_symbol_value: *first_symbol_value,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum SymbolSlice<'a> {
    Owned(&'a [String]),
    Static(&'static [&'static str]),
}

impl<'a> SymbolSlice<'a> {
    fn len(&self) -> usize {
        match self {
            Self::Owned(s) => s.len(),
            Self::Static(s) => s.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, idx: usize) -> &'a str {
        match self {
            Self::Owned(s) => s[idx].as_str(),
            Self::Static(s) => s[idx],
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum AdditiveSlice<'a> {
    Owned(&'a [(i32, String)]),
    Static(&'static [(i32, &'static str)]),
}

impl<'a> AdditiveSlice<'a> {
    fn is_empty(&self) -> bool {
        match self {
            Self::Owned(s) => s.is_empty(),
            Self::Static(s) => s.is_empty(),
        }
    }

    fn find_zero(&self) -> Option<&'a str> {
        match self {
            Self::Owned(s) => s.iter().find(|(w, _)| *w == 0).map(|(_, sym)| sym.as_str()),
            Self::Static(s) => s.iter().find(|(w, _)| *w == 0).map(|&(_, sym)| sym),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum RangeRef<'a> {
    Borrowed(&'a CounterRange),
    Bounded(i32, i32),
}

#[derive(Debug, Clone, Copy)]
struct ResolvedRuleRef<'a> {
    system: ResolvedSystem,
    symbols: SymbolSlice<'a>,
    additive_symbols: AdditiveSlice<'a>,
    negative: Option<&'a CounterNegative>,
    prefix: Option<&'a str>,
    suffix: Option<&'a str>,
    range: Option<RangeRef<'a>>,
    pad: Option<(usize, &'a str)>,
    fallback: Option<&'a str>,
}

const DECIMAL_DIGITS: &[&str] = &["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
const LOWER_GREEK: &[&str] = &[
    "α", "β", "γ", "δ", "ε", "ζ", "η", "θ", "ι", "κ", "λ", "μ", "ν", "ξ", "ο", "π", "ρ", "σ", "τ",
    "υ", "φ", "χ", "ψ", "ω",
];
const CJK_DECIMAL: &[&str] = &["〇", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
const ARABIC_INDIC: &[&str] = &["٠", "١", "٢", "٣", "٤", "٥", "٦", "٧", "٨", "٩"];
const PERSIAN_DIGITS: &[&str] = &["۰", "۱", "۲", "۳", "۴", "۵", "۶", "۷", "۸", "۹"];

impl ResolvedRuleRef<'_> {
    const fn decimal() -> Self {
        Self {
            system: ResolvedSystem::Numeric,
            symbols: SymbolSlice::Static(DECIMAL_DIGITS),
            additive_symbols: AdditiveSlice::Static(&[]),
            negative: None,
            prefix: None,
            suffix: None,
            range: None,
            pad: None,
            fallback: None,
        }
    }

    fn range_contains(&self, value: i32) -> bool {
        match self.range {
            None => match self.system {
                ResolvedSystem::Alphabetic | ResolvedSystem::Symbolic => value >= 1,
                ResolvedSystem::Additive => value >= 0,
                ResolvedSystem::Cyclic | ResolvedSystem::Numeric | ResolvedSystem::Fixed { .. } => {
                    true
                }
            },
            Some(RangeRef::Bounded(lo, hi)) => value >= lo && value <= hi,
            Some(RangeRef::Borrowed(r)) => match r {
                CounterRange::Auto => match self.system {
                    ResolvedSystem::Alphabetic | ResolvedSystem::Symbolic => value >= 1,
                    ResolvedSystem::Additive => value >= 0,
                    ResolvedSystem::Cyclic
                    | ResolvedSystem::Numeric
                    | ResolvedSystem::Fixed { .. } => true,
                },
                CounterRange::Bounds(ranges) => ranges.iter().any(|&(lo, hi)| {
                    let ge_lo = lo.is_none_or(|l| value >= l);
                    let le_hi = hi.is_none_or(|h| value <= h);
                    ge_lo && le_hi
                }),
            },
        }
    }
}

#[allow(clippy::too_many_lines)]
fn generate_representation(rule: &ResolvedRuleRef<'_>, value: i32) -> Option<String> {
    let uses_negative = matches!(
        rule.system,
        ResolvedSystem::Numeric | ResolvedSystem::Additive
    );
    let abs_val = value.unsigned_abs();
    let base_repr = match rule.system {
        ResolvedSystem::Cyclic => {
            if rule.symbols.is_empty() {
                return None;
            }
            let n = i64::try_from(rule.symbols.len()).unwrap_or(1);
            let idx = (i64::from(value) - 1).rem_euclid(n) as usize;
            rule.symbols.get(idx).to_string()
        }
        ResolvedSystem::Fixed { first_symbol_value } => {
            let offset = i64::from(value) - i64::from(first_symbol_value);
            if offset < 0 || offset as usize >= rule.symbols.len() {
                return None;
            }
            rule.symbols.get(offset as usize).to_string()
        }
        ResolvedSystem::Numeric => {
            if rule.symbols.len() < 2 {
                return None;
            }
            let base = rule.symbols.len() as u64;
            let mut v = u64::from(abs_val);
            if v == 0 {
                rule.symbols.get(0).to_string()
            } else {
                let mut parts = Vec::new();
                while v > 0 {
                    let digit = (v % base) as usize;
                    parts.push(rule.symbols.get(digit));
                    v /= base;
                }
                parts.reverse();
                parts.concat()
            }
        }
        ResolvedSystem::Alphabetic => {
            if rule.symbols.len() < 2 || value <= 0 {
                return None;
            }
            let base = rule.symbols.len() as u64;
            let mut v = u64::from(value as u32);
            let mut parts = Vec::new();
            while v > 0 {
                v -= 1;
                let digit = (v % base) as usize;
                parts.push(rule.symbols.get(digit));
                v /= base;
            }
            parts.reverse();
            parts.concat()
        }
        ResolvedSystem::Symbolic => {
            if rule.symbols.is_empty() || value <= 0 {
                return None;
            }
            let n = rule.symbols.len() as u32;
            let v = value as u32;
            let chosen = ((v - 1) % n) as usize;
            let repeat = ((v - 1) / n + 1) as usize;
            if repeat > MAX_SYMBOLIC_LEN {
                return None;
            }
            rule.symbols.get(chosen).repeat(repeat)
        }
        ResolvedSystem::Additive => {
            if rule.additive_symbols.is_empty() {
                return None;
            }
            if abs_val == 0 {
                return rule.additive_symbols.find_zero().map(ToString::to_string);
            }
            let mut rem = u64::from(abs_val);
            let mut out = String::new();
            let mut apply_entry = |weight: i32, sym: &str| -> bool {
                if weight <= 0 {
                    return true;
                }
                let w = weight as u64;
                while rem >= w {
                    out.push_str(sym);
                    rem -= w;
                    if out.len() > 256 {
                        return false;
                    }
                }
                true
            };
            match rule.additive_symbols {
                AdditiveSlice::Owned(list) => {
                    for &(weight, ref sym) in list {
                        if !apply_entry(weight, sym.as_str()) {
                            return None;
                        }
                    }
                }
                AdditiveSlice::Static(list) => {
                    for &(weight, sym) in list {
                        if !apply_entry(weight, sym) {
                            return None;
                        }
                    }
                }
            }
            if rem != 0 {
                return None;
            }
            out
        }
    };

    if uses_negative && value < 0 {
        let neg = rule.negative;
        let pre = neg.map_or("-", |n| n.prefix.as_str());
        let suf = neg.map_or("", |n| n.suffix.as_str());
        Some(format!("{pre}{base_repr}{suf}"))
    } else {
        Some(base_repr)
    }
}

/// Maximum `pad` minimum-length honored by `@counter-style` to prevent memory exhaustion.
const MAX_PAD_LENGTH: usize = 128;
/// Maximum byte length of a padded counter representation.
const MAX_PAD_OUTPUT_BYTES: usize = 1024;

fn apply_pad(
    repr: String,
    min_length: usize,
    symbol: &str,
    is_negative: bool,
    neg: Option<&CounterNegative>,
) -> String {
    let capped_min = min_length.min(MAX_PAD_LENGTH);
    let char_len = repr.chars().count();
    if char_len >= capped_min || symbol.is_empty() {
        return repr;
    }
    let needed = capped_min - char_len;
    let max_repeats = MAX_PAD_OUTPUT_BYTES
        .saturating_sub(repr.len())
        .checked_div(symbol.len())
        .unwrap_or(0);
    let repeats = needed.min(max_repeats);
    if repeats == 0 {
        return repr;
    }
    let padding = symbol.repeat(repeats);
    if is_negative {
        let pre = neg.map_or("-", |n| n.prefix.as_str());
        if let Some(rest) = repr.strip_prefix(pre) {
            return format!("{pre}{padding}{rest}");
        }
    }
    format!("{padding}{repr}")
}

fn is_forbidden_counter_style_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "none"
            | "decimal"
            | "disc"
            | "circle"
            | "square"
            | "disclosure-open"
            | "disclosure-closed"
            | "initial"
            | "inherit"
            | "unset"
            | "revert"
            | "revert-layer"
    )
}

/// Returns `Some(canonical_name)` if `ident` names a predefined W3C counter style.
#[must_use]
pub fn is_predefined_counter_style(ident: &str) -> bool {
    matches!(
        ident.to_ascii_lowercase().as_str(),
        "decimal"
            | "decimal-leading-zero"
            | "lower-roman"
            | "upper-roman"
            | "lower-alpha"
            | "lower-latin"
            | "upper-alpha"
            | "upper-latin"
            | "lower-greek"
            | "cjk-decimal"
            | "hiragana"
            | "katakana"
            | "arabic-indic"
            | "persian"
            | "hebrew"
            | "armenian"
            | "georgian"
            | "disc"
            | "circle"
            | "square"
            | "disclosure-open"
            | "disclosure-closed"
    )
}

fn predefined_rule(key: &str) -> Option<ResolvedRuleRef<'static>> {
    const fn make(
        system: ResolvedSystem,
        syms: &'static [&'static str],
        suffix: &'static str,
    ) -> ResolvedRuleRef<'static> {
        ResolvedRuleRef {
            system,
            symbols: SymbolSlice::Static(syms),
            additive_symbols: AdditiveSlice::Static(&[]),
            negative: None,
            prefix: None,
            suffix: Some(suffix),
            range: None,
            pad: None,
            fallback: None,
        }
    }
    const fn make_additive(
        table: &'static [(i32, &'static str)],
        range: (i32, i32),
        suffix: &'static str,
    ) -> ResolvedRuleRef<'static> {
        ResolvedRuleRef {
            system: ResolvedSystem::Additive,
            symbols: SymbolSlice::Static(&[]),
            additive_symbols: AdditiveSlice::Static(table),
            negative: None,
            prefix: None,
            suffix: Some(suffix),
            range: Some(RangeRef::Bounded(range.0, range.1)),
            pad: None,
            fallback: None,
        }
    }
    match key {
        "decimal" => Some(ResolvedRuleRef::decimal()),
        "decimal-leading-zero" => Some(ResolvedRuleRef {
            pad: Some((2, "0")),
            ..ResolvedRuleRef::decimal()
        }),
        "lower-roman" => Some(make_additive(LOWER_ROMAN_TABLE, (1, 3999), ". ")),
        "upper-roman" => Some(make_additive(UPPER_ROMAN_TABLE, (1, 3999), ". ")),
        "lower-alpha" | "lower-latin" => Some(make(ResolvedSystem::Alphabetic, LOWER_ALPHA, ". ")),
        "upper-alpha" | "upper-latin" => Some(make(ResolvedSystem::Alphabetic, UPPER_ALPHA, ". ")),
        "hebrew" => Some(make_additive(HEBREW_TABLE, (1, 1999), ". ")),
        "armenian" => Some(make_additive(ARMENIAN_TABLE, (1, 9999), ". ")),
        "georgian" => Some(make_additive(GEORGIAN_TABLE, (1, 19999), ". ")),
        "lower-greek" => Some(make(ResolvedSystem::Alphabetic, LOWER_GREEK, ". ")),
        "cjk-decimal" => Some(make(ResolvedSystem::Numeric, CJK_DECIMAL, "、")),
        "arabic-indic" => Some(make(ResolvedSystem::Numeric, ARABIC_INDIC, ". ")),
        "persian" => Some(make(ResolvedSystem::Numeric, PERSIAN_DIGITS, ". ")),
        "hiragana" => Some(make(ResolvedSystem::Alphabetic, HIRAGANA, "、")),
        "katakana" => Some(make(ResolvedSystem::Alphabetic, KATAKANA, "、")),
        "disc" => Some(make(ResolvedSystem::Cyclic, &["•"], " ")),
        "circle" => Some(make(ResolvedSystem::Cyclic, &["◦"], " ")),
        "square" => Some(make(ResolvedSystem::Cyclic, &["▪"], " ")),
        "disclosure-open" => Some(make(ResolvedSystem::Cyclic, &["▾"], " ")),
        "disclosure-closed" => Some(make(ResolvedSystem::Cyclic, &["▸"], " ")),
        _ => None,
    }
}

const LOWER_ALPHA: &[&str] = &[
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s",
    "t", "u", "v", "w", "x", "y", "z",
];

const UPPER_ALPHA: &[&str] = &[
    "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S",
    "T", "U", "V", "W", "X", "Y", "Z",
];

const LOWER_ROMAN_TABLE: &[(i32, &str)] = &[
    (1000, "m"),
    (900, "cm"),
    (500, "d"),
    (400, "cd"),
    (100, "c"),
    (90, "xc"),
    (50, "l"),
    (40, "xl"),
    (10, "x"),
    (9, "ix"),
    (5, "v"),
    (4, "iv"),
    (1, "i"),
];

const UPPER_ROMAN_TABLE: &[(i32, &str)] = &[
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

const HEBREW_TABLE: &[(i32, &str)] = &[
    (1000, "א׳"),
    (400, "ת"),
    (300, "ש"),
    (200, "ר"),
    (100, "ק"),
    (90, "צ"),
    (80, "פ"),
    (70, "ע"),
    (60, "ס"),
    (50, "נ"),
    (40, "מ"),
    (30, "ל"),
    (20, "כ"),
    (19, "יט"),
    (18, "יח"),
    (17, "יז"),
    (16, "טז"),
    (15, "טו"),
    (10, "י"),
    (9, "ט"),
    (8, "ח"),
    (7, "ז"),
    (6, "ו"),
    (5, "ה"),
    (4, "ד"),
    (3, "ג"),
    (2, "ב"),
    (1, "א"),
];

const ARMENIAN_TABLE: &[(i32, &str)] = &[
    (9000, "Ք"),
    (8000, "Փ"),
    (7000, "Ւ"),
    (6000, "Ց"),
    (5000, "Ր"),
    (4000, "Տ"),
    (3000, "Վ"),
    (2000, "Ս"),
    (1000, "Ռ"),
    (900, "Ջ"),
    (800, "Պ"),
    (700, "Չ"),
    (600, "Ո"),
    (500, "Շ"),
    (400, "Ն"),
    (300, "Յ"),
    (200, "Մ"),
    (100, "Ճ"),
    (90, "Ղ"),
    (80, "Ձ"),
    (70, "Հ"),
    (60, "Կ"),
    (50, "Ծ"),
    (40, "Խ"),
    (30, "Լ"),
    (20, "Ի"),
    (10, "Ժ"),
    (9, "Թ"),
    (8, "Ը"),
    (7, "Է"),
    (6, "Զ"),
    (5, "Ե"),
    (4, "Դ"),
    (3, "Գ"),
    (2, "Բ"),
    (1, "Ա"),
];

const GEORGIAN_TABLE: &[(i32, &str)] = &[
    (10000, "ჵ"),
    (9000, "ჰ"),
    (8000, "ჯ"),
    (7000, "ჴ"),
    (6000, "ხ"),
    (5000, "ჭ"),
    (4000, "წ"),
    (3000, "ძ"),
    (2000, "ც"),
    (1000, "ჩ"),
    (900, "შ"),
    (800, "ყ"),
    (700, "ღ"),
    (600, "ქ"),
    (500, "ფ"),
    (400, "ჳ"),
    (300, "ტ"),
    (200, "ს"),
    (100, "რ"),
    (90, "ჟ"),
    (80, "პ"),
    (70, "ო"),
    (60, "ჲ"),
    (50, "ნ"),
    (40, "მ"),
    (30, "ლ"),
    (20, "კ"),
    (10, "ი"),
    (9, "თ"),
    (8, "ჱ"),
    (7, "ზ"),
    (6, "ვ"),
    (5, "ე"),
    (4, "დ"),
    (3, "გ"),
    (2, "ბ"),
    (1, "ა"),
];

const HIRAGANA: &[&str] = &[
    "あ", "い", "う", "え", "お", "か", "き", "く", "け", "こ", "さ", "し", "す", "せ", "そ", "た",
    "ち", "つ", "て", "と", "な", "に", "ぬ", "ね", "の", "は", "ひ", "ふ", "へ", "ほ", "ま", "み",
    "む", "め", "も", "や", "ゆ", "よ", "ら", "り", "る", "れ", "ろ", "わ", "ゐ", "ゑ", "を", "ん",
];

const KATAKANA: &[&str] = &[
    "ア", "イ", "ウ", "エ", "オ", "カ", "キ", "ク", "ケ", "コ", "サ", "シ", "ス", "セ", "ソ", "タ",
    "チ", "ツ", "テ", "ト", "ナ", "ニ", "ヌ", "ネ", "ノ", "ハ", "ヒ", "フ", "ヘ", "ホ", "マ", "ミ",
    "ム", "メ", "モ", "ヤ", "ユ", "ヨ", "ラ", "リ", "ル", "レ", "ロ", "ワ", "ヰ", "ヱ", "ヲ", "ン",
];

/// Formats a predefined W3C CSS Counter Styles Level 3 style into `(repr, prefix, suffix)`.
#[must_use]
pub fn format_predefined(key: &str, value: i32) -> Option<(String, &'static str, &'static str)> {
    let lower = ascii_lowercase_cow(key);
    match lower.as_ref() {
        "decimal" => Some((value.to_string(), "", ". ")),
        "decimal-leading-zero" => {
            let s = if (0..10).contains(&value) {
                format!("0{value}")
            } else if (-9..0).contains(&value) {
                format!("-0{}", value.unsigned_abs())
            } else {
                value.to_string()
            };
            Some((s, "", ". "))
        }
        "lower-roman" => Some((crate::format_roman(value, false), "", ". ")),
        "upper-roman" => Some((crate::format_roman(value, true), "", ". ")),
        "lower-alpha" | "lower-latin" => Some((crate::format_alpha(value, false), "", ". ")),
        "upper-alpha" | "upper-latin" => Some((crate::format_alpha(value, true), "", ". ")),
        "lower-greek" => Some((format_alphabetic_slice(value, LOWER_GREEK), "", ". ")),
        "cjk-decimal" => Some((format_numeric_slice(value, CJK_DECIMAL), "", "、")),
        "hiragana" => Some((format_alphabetic_slice(value, HIRAGANA), "", "、")),
        "katakana" => Some((format_alphabetic_slice(value, KATAKANA), "", "、")),
        "arabic-indic" => Some((format_numeric_slice(value, ARABIC_INDIC), "", ". ")),
        "persian" => Some((format_numeric_slice(value, PERSIAN_DIGITS), "", ". ")),
        "hebrew" => Some((format_hebrew(value), "", ". ")),
        "armenian" => Some((format_armenian(value), "", ". ")),
        "georgian" => Some((format_georgian(value), "", ". ")),
        "disc" => Some(("•".to_string(), "", " ")),
        "circle" => Some(("◦".to_string(), "", " ")),
        "square" => Some(("▪".to_string(), "", " ")),
        "disclosure-open" => Some(("▾".to_string(), "", " ")),
        "disclosure-closed" => Some(("▸".to_string(), "", " ")),
        _ => None,
    }
}

fn format_numeric_slice(value: i32, digits: &[&str]) -> String {
    let base = digits.len() as u64;
    let mut v = u64::from(value.unsigned_abs());
    let body = if v == 0 {
        digits[0].to_string()
    } else {
        let mut parts = Vec::new();
        while v > 0 {
            parts.push(digits[(v % base) as usize]);
            v /= base;
        }
        parts.reverse();
        parts.concat()
    };
    if value < 0 { format!("-{body}") } else { body }
}

fn format_alphabetic_slice(value: i32, syms: &[&str]) -> String {
    if value <= 0 {
        return value.to_string();
    }
    let base = syms.len() as u64;
    let mut v = u64::from(value as u32);
    let mut parts = Vec::new();
    while v > 0 {
        v -= 1;
        parts.push(syms[(v % base) as usize]);
        v /= base;
    }
    parts.reverse();
    parts.concat()
}

fn format_additive_table(value: i32, table: &[(i32, &str)], min: i32, max: i32) -> String {
    if !(min..=max).contains(&value) {
        return value.to_string();
    }
    let mut rem = value;
    let mut out = String::new();
    for &(w, sym) in table {
        while rem >= w {
            out.push_str(sym);
            rem -= w;
        }
    }
    out
}

fn format_hebrew(value: i32) -> String {
    const TABLE: &[(i32, &str)] = &[
        (1000, "א׳"),
        (400, "ת"),
        (300, "ש"),
        (200, "ר"),
        (100, "ק"),
        (90, "צ"),
        (80, "פ"),
        (70, "ע"),
        (60, "ס"),
        (50, "נ"),
        (40, "מ"),
        (30, "ל"),
        (20, "כ"),
        (19, "יט"),
        (18, "יח"),
        (17, "יז"),
        (16, "טז"),
        (15, "טו"),
        (10, "י"),
        (9, "ט"),
        (8, "ח"),
        (7, "ז"),
        (6, "ו"),
        (5, "ה"),
        (4, "ד"),
        (3, "ג"),
        (2, "ב"),
        (1, "א"),
    ];
    format_additive_table(value, TABLE, 1, 1999)
}

fn format_armenian(value: i32) -> String {
    const TABLE: &[(i32, &str)] = &[
        (9000, "Ք"),
        (8000, "Փ"),
        (7000, "Ւ"),
        (6000, "Ց"),
        (5000, "Ր"),
        (4000, "Տ"),
        (3000, "Վ"),
        (2000, "Ս"),
        (1000, "Ռ"),
        (900, "Ջ"),
        (800, "Պ"),
        (700, "Չ"),
        (600, "Ո"),
        (500, "Շ"),
        (400, "Ն"),
        (300, "Յ"),
        (200, "Մ"),
        (100, "Ճ"),
        (90, "Ղ"),
        (80, "Ձ"),
        (70, "Հ"),
        (60, "Կ"),
        (50, "Ծ"),
        (40, "Խ"),
        (30, "Լ"),
        (20, "Ի"),
        (10, "Ժ"),
        (9, "Թ"),
        (8, "Ը"),
        (7, "Է"),
        (6, "Զ"),
        (5, "Ե"),
        (4, "Դ"),
        (3, "Գ"),
        (2, "Բ"),
        (1, "Ա"),
    ];
    format_additive_table(value, TABLE, 1, 9999)
}

fn format_georgian(value: i32) -> String {
    const TABLE: &[(i32, &str)] = &[
        (10000, "ჵ"),
        (9000, "ჰ"),
        (8000, "ჯ"),
        (7000, "ჴ"),
        (6000, "ხ"),
        (5000, "ჭ"),
        (4000, "წ"),
        (3000, "ძ"),
        (2000, "ც"),
        (1000, "ჩ"),
        (900, "შ"),
        (800, "ყ"),
        (700, "ღ"),
        (600, "ქ"),
        (500, "ფ"),
        (400, "ჳ"),
        (300, "ტ"),
        (200, "ს"),
        (100, "რ"),
        (90, "ჟ"),
        (80, "პ"),
        (70, "ო"),
        (60, "ჲ"),
        (50, "ნ"),
        (40, "მ"),
        (30, "ლ"),
        (20, "კ"),
        (10, "ი"),
        (9, "თ"),
        (8, "ჱ"),
        (7, "ზ"),
        (6, "ვ"),
        (5, "ე"),
        (4, "დ"),
        (3, "გ"),
        (2, "ბ"),
        (1, "ა"),
    ];
    format_additive_table(value, TABLE, 1, 19999)
}

/// Parses the descriptors inside `@counter-style <name> { ... }`.
pub(crate) fn parse_counter_style_block(
    name: String,
    layer: Option<String>,
    input: &mut Parser<'_, '_>,
) -> CounterStyleRule {
    let mut rule = CounterStyleRule::new(name);
    rule.layer = layer;
    let mut parser = CounterStyleDescriptorParser { rule: &mut rule };
    let iter = cssparser::RuleBodyParser::new(input, &mut parser);
    for _ in iter {}
    rule
}

struct CounterStyleDescriptorParser<'a> {
    rule: &'a mut CounterStyleRule,
}

impl<'i> cssparser::DeclarationParser<'i> for CounterStyleDescriptorParser<'_> {
    type Declaration = ();
    type Error = ();

    fn parse_value<'t>(
        &mut self,
        name: cssparser::CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
        _declaration_start: &cssparser::ParserState,
    ) -> Result<Self::Declaration, ParseError<'i, Self::Error>> {
        let exhausted = |p: &mut Parser<'_, '_>| {
            p.skip_whitespace();
            p.is_exhausted()
        };
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "system" => {
                if let Some(sys) = parse_system(input)
                    && exhausted(input)
                {
                    self.rule.system = sys;
                    self.rule.system_specified = true;
                }
            }
            "symbols" => {
                let syms = parse_symbol_list(input);
                if !syms.is_empty() && exhausted(input) {
                    self.rule.symbols = syms;
                }
            }
            "additive-symbols" => {
                if let Some(pairs) = parse_additive_symbols(input)
                    && exhausted(input)
                {
                    self.rule.additive_symbols = pairs;
                }
            }
            "negative" => {
                if let Some(prefix) = parse_symbol(input) {
                    let suffix = input
                        .try_parse(|p| parse_symbol(p).ok_or(()))
                        .unwrap_or_default();
                    if exhausted(input) {
                        self.rule.negative = Some(CounterNegative { prefix, suffix });
                    }
                }
            }
            "prefix" => {
                if let Some(sym) = parse_symbol(input)
                    && exhausted(input)
                {
                    self.rule.prefix = Some(sym);
                }
            }
            "suffix" => {
                if let Some(sym) = parse_symbol(input)
                    && exhausted(input)
                {
                    self.rule.suffix = Some(sym);
                }
            }
            "range" => {
                if let Some(r) = parse_range(input)
                    && exhausted(input)
                {
                    self.rule.range = Some(r);
                }
            }
            "pad" => {
                let parsed = if let Ok(len) = input.try_parse(Parser::expect_integer) {
                    if len >= 0
                        && let Ok(sym) = input.try_parse(|p| parse_symbol(p).ok_or(()))
                    {
                        Some((len, sym))
                    } else {
                        None
                    }
                } else if let Ok(sym) = input.try_parse(|p| parse_symbol(p).ok_or(()))
                    && let Ok(len) = input.expect_integer()
                    && len >= 0
                {
                    Some((len, sym))
                } else {
                    None
                };
                if let Some((len, sym)) = parsed
                    && exhausted(input)
                {
                    self.rule.pad = Some(CounterPad {
                        min_length: (len as usize).min(MAX_PAD_LENGTH),
                        symbol: sym,
                    });
                }
            }
            "fallback" => {
                if let Ok(ident) = input.expect_ident() {
                    let fb = ident.to_string();
                    if exhausted(input) {
                        self.rule.fallback = Some(fb);
                    }
                }
            }
            _ => while input.next().is_ok() {},
        }
        while input.next().is_ok() {}
        Ok(())
    }
}

impl<'i> cssparser::AtRuleParser<'i> for CounterStyleDescriptorParser<'_> {
    type Prelude = ();
    type AtRule = ();
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        name: cssparser::CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        Err(input.new_error(BasicParseErrorKind::AtRuleInvalid(name)))
    }
}

impl cssparser::QualifiedRuleParser<'_> for CounterStyleDescriptorParser<'_> {
    type Prelude = ();
    type QualifiedRule = ();
    type Error = ();
}

impl cssparser::RuleBodyItemParser<'_, (), ()> for CounterStyleDescriptorParser<'_> {
    fn parse_declarations(&self) -> bool {
        true
    }
    fn parse_qualified(&self) -> bool {
        false
    }
}

fn parse_symbol(input: &mut Parser<'_, '_>) -> Option<String> {
    match input.next().ok()?.clone() {
        Token::QuotedString(s) | Token::Ident(s) => Some(s.to_string()),
        _ => None,
    }
}

fn parse_symbol_list(input: &mut Parser<'_, '_>) -> Vec<String> {
    let mut syms = Vec::new();
    while let Ok(sym) = input.try_parse(|p| parse_symbol(p).ok_or(())) {
        syms.push(sym);
    }
    syms
}

fn parse_system(input: &mut Parser<'_, '_>) -> Option<CounterSystem> {
    let ident = input.expect_ident().ok()?.clone();
    if ident.eq_ignore_ascii_case("cyclic") {
        Some(CounterSystem::Cyclic)
    } else if ident.eq_ignore_ascii_case("numeric") {
        Some(CounterSystem::Numeric)
    } else if ident.eq_ignore_ascii_case("alphabetic") {
        Some(CounterSystem::Alphabetic)
    } else if ident.eq_ignore_ascii_case("symbolic") {
        Some(CounterSystem::Symbolic)
    } else if ident.eq_ignore_ascii_case("additive") {
        Some(CounterSystem::Additive)
    } else if ident.eq_ignore_ascii_case("fixed") {
        let first_symbol_value = input.try_parse(Parser::expect_integer).unwrap_or(1);
        Some(CounterSystem::Fixed { first_symbol_value })
    } else if ident.eq_ignore_ascii_case("extends") {
        let target = input.expect_ident().ok()?;
        Some(CounterSystem::Extends(target.to_string()))
    } else {
        None
    }
}

fn parse_additive_symbols(input: &mut Parser<'_, '_>) -> Option<Vec<(i32, String)>> {
    let mut pairs = Vec::new();
    input
        .parse_comma_separated(|i| -> Result<(), ParseError<'_, ()>> {
            let weight = i.expect_integer().map_err(ParseError::from)?;
            let sym = parse_symbol(i).ok_or_else(|| i.new_custom_error(()))?;
            pairs.push((weight, sym));
            Ok(())
        })
        .ok()?;
    if pairs.is_empty() { None } else { Some(pairs) }
}

fn parse_range(input: &mut Parser<'_, '_>) -> Option<CounterRange> {
    if input.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
        return Some(CounterRange::Auto);
    }
    let bounds = input
        .parse_comma_separated(
            |i| -> Result<(Option<i32>, Option<i32>), ParseError<'_, ()>> {
                let lo = parse_range_bound(i).ok_or_else(|| i.new_custom_error(()))?;
                let hi = parse_range_bound(i).ok_or_else(|| i.new_custom_error(()))?;
                Ok((lo, hi))
            },
        )
        .ok()?;
    if bounds.is_empty() {
        None
    } else {
        Some(CounterRange::Bounds(bounds))
    }
}

#[allow(clippy::option_option)]
fn parse_range_bound(input: &mut Parser<'_, '_>) -> Option<Option<i32>> {
    if input
        .try_parse(|i| i.expect_ident_matching("infinite"))
        .is_ok()
    {
        return Some(None);
    }
    input.expect_integer().ok().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_sheet_rules(css: &str) -> CounterStyleRegistry {
        let sheet = crate::parse_stylesheet(css);
        let ranks = crate::cascade::compute_layer_ranks(&sheet.layers);
        CounterStyleRegistry::from_rules(&sheet.counter_styles, &ranks)
    }

    #[test]
    fn cyclic_and_affixes() {
        let reg = parse_sheet_rules(
            r#"@counter-style stars { system: cyclic; symbols: "*" "†" "‡"; prefix: "["; suffix: "] "; }"#,
        );
        assert_eq!(reg.format_value("stars", 1), "*");
        assert_eq!(reg.format_value("stars", 2), "†");
        assert_eq!(reg.format_value("stars", 4), "*");
        assert_eq!(reg.format_marker("stars", 1), "[*] ");
    }

    #[test]
    fn numeric_negative_and_pad() {
        let reg = parse_sheet_rules(
            r#"
            @counter-style bin { system: numeric; symbols: "0" "1"; pad: 4 "0"; negative: "(" ")"; }
            @counter-style bin6 { system: numeric; symbols: "0" "1"; pad: 6 "0"; negative: "(" ")"; }
            "#,
        );
        assert_eq!(reg.format_value("bin", 5), "0101");
        // Per CSS Counter Styles Level 3 §4.2, pad width includes negative affixes.
        assert_eq!(reg.format_value("bin", -3), "(11)");
        assert_eq!(reg.format_value("bin6", -3), "(0011)");
    }

    #[test]
    fn alphabetic_and_symbolic() {
        let reg = parse_sheet_rules(
            r#"
            @counter-style pair { system: alphabetic; symbols: "A" "B"; }
            @counter-style sym { system: symbolic; symbols: "x" "y"; }
            "#,
        );
        assert_eq!(reg.format_value("pair", 1), "A");
        assert_eq!(reg.format_value("pair", 2), "B");
        assert_eq!(reg.format_value("pair", 3), "AA");
        assert_eq!(reg.format_value("sym", 1), "x");
        assert_eq!(reg.format_value("sym", 3), "xx");
        assert_eq!(reg.format_value("sym", 4), "yy");
    }

    #[test]
    fn additive_and_fixed_with_range_fallback() {
        let reg = parse_sheet_rules(
            r#"
            @counter-style mini-roman {
                system: additive;
                range: 1 10;
                additive-symbols: 10 "X", 9 "IX", 5 "V", 4 "IV", 1 "I";
            }
            @counter-style dice {
                system: fixed 1;
                symbols: "⚀" "⚁" "⚂";
                fallback: decimal;
            }
            "#,
        );
        assert_eq!(reg.format_value("mini-roman", 4), "IV");
        assert_eq!(reg.format_value("mini-roman", 9), "IX");
        assert_eq!(reg.format_value("mini-roman", 11), "11");
        assert_eq!(reg.format_value("dice", 2), "⚁");
        assert_eq!(reg.format_value("dice", 4), "4");
    }

    #[test]
    fn extends_and_cycle_protection() {
        let reg = parse_sheet_rules(
            r#"
            @counter-style base { system: cyclic; symbols: "◆"; suffix: " "; }
            @counter-style derived { system: extends base; prefix: ">> "; }
            @counter-style loop-a { system: extends loop-b; }
            @counter-style loop-b { system: extends loop-a; }
            @counter-style fb-a { system: fixed; symbols: "!"; range: 1 1; fallback: fb-b; }
            @counter-style fb-b { system: fixed; symbols: "?"; range: 2 2; fallback: fb-a; }
            "#,
        );
        assert_eq!(reg.format_marker("derived", 1), ">> ◆ ");
        assert_eq!(reg.format_value("loop-a", 3), "3");
        assert_eq!(reg.format_value("fb-a", 99), "99");
    }

    #[test]
    fn layer_priority_overrides_counter_style() {
        let reg = parse_sheet_rules(
            r#"
            @layer base, theme;
            @layer theme {
                @counter-style badge { system: cyclic; symbols: "T"; }
            }
            @layer base {
                @counter-style badge { system: cyclic; symbols: "B"; }
            }
            "#,
        );
        assert_eq!(reg.format_value("badge", 1), "T");
    }

    #[test]
    fn predefined_international_styles() {
        let reg = CounterStyleRegistry::default();
        assert_eq!(reg.format_value("lower-greek", 1), "α");
        assert_eq!(reg.format_value("lower-greek", 3), "γ");
        assert_eq!(reg.format_value("cjk-decimal", 12), "一二");
        assert_eq!(reg.format_value("arabic-indic", 42), "٤٢");
        assert_eq!(reg.format_value("persian", 7), "۷");
        assert_eq!(reg.format_value("hebrew", 15), "טו");
        assert_eq!(reg.format_value("armenian", 1), "Ա");
        assert_eq!(reg.format_value("georgian", 1), "ა");
        assert_eq!(reg.format_value("disclosure-open", 1), "▾");
        assert_eq!(reg.format_value("disclosure-closed", 1), "▸");
    }

    #[test]
    fn extends_predefined_lower_roman_and_rejects_malformed_additive_symbols() {
        let reg = parse_sheet_rules(
            r#"
            @counter-style paren-roman {
                system: extends lower-roman;
                prefix: "(";
                suffix: ") ";
            }
            @counter-style bad-add {
                system: additive;
                additive-symbols: 10 "X", oops;
            }
            "#,
        );
        assert_eq!(reg.format_value("paren-roman", 4), "iv");
        assert_eq!(reg.format_marker("paren-roman", 4), "(iv) ");
        assert!(reg.get("bad-add").is_none());
    }

    #[test]
    fn additive_negative_strict_weights_reversed_pad_and_nested_layers() {
        let reg = parse_sheet_rules(
            r#"
            @counter-style neg-add {
                system: additive;
                range: -10 10;
                negative: "(" ")";
                additive-symbols: 5 "V", 1 "I";
            }
            @counter-style dup-weight {
                system: additive;
                additive-symbols: 10 "X", 10 "Y", 1 "I";
            }
            @counter-style rev-pad {
                system: extends decimal;
                pad: "0" 3;
            }
            @counter-style bad-pad {
                system: extends decimal;
                pad: 3 "0" extra;
            }
            @layer a {
                @counter-style layered {
                    system: cyclic;
                    symbols: "PARENT";
                }
            }
            @layer a.b {
                @counter-style layered {
                    system: cyclic;
                    symbols: "CHILD";
                }
            }
            "#,
        );
        assert_eq!(reg.format_value("neg-add", -6), "(VI)");
        assert_eq!(reg.format_value("neg-add", 6), "VI");
        assert!(reg.get("dup-weight").is_none());
        assert_eq!(reg.format_value("rev-pad", 7), "007");
        assert!(reg.get("bad-pad").unwrap().pad.is_none());
        // CSS Cascade 5: nested `@layer a.b` ranks strictly below parent `@layer a`.
        assert_eq!(reg.format_value("layered", 1), "PARENT");
    }
}
