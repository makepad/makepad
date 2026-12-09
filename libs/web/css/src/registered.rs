#![forbid(unsafe_code)]
//! Registered custom properties (CSS Properties and Values API 1): the `@property` rule, its
//! syntax strings, and the pass that gives a registered name its initial value and its
//! inheritance.
//!
//! A registered value is kept as the tokens it was declared with: it is checked against its
//! syntax, not converted to a computed value.

use crate::parser::{parse_declaration_list, trim_ws};
use crate::shorthand::{ident_in, trim, Builder};
use crate::style::{CustomProperties, PropId};
use crate::tokenizer::{tokenize, Token};
use crate::values::{comp_ident, contains_var, parse_angle, parse_color, parse_length, parse_number, split_commas, split_components, LengthCtx};
use makepad_web_types::Color;
use std::collections::HashMap;
use std::sync::Arc;

/// One `<name>` of a syntax string, or a keyword it lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyntaxType {
    Length,
    Number,
    Percentage,
    LengthPercentage,
    Color,
    Image,
    Url,
    Integer,
    Angle,
    Time,
    Resolution,
    TransformFunction,
    TransformList,
    CustomIdent,
    String,
    /// A literal identifier, matched case-sensitively.
    Keyword(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Multiplier {
    One,
    /// `+`: one or more, separated by spaces.
    Space,
    /// `#`: one or more, separated by commas.
    Comma,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// `*`: any token sequence.
    Universal,
    /// The alternatives of the string, tried in order.
    Typed(Vec<(SyntaxType, Multiplier)>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct PropertyRule {
    pub name: String,
    pub syntax: Syntax,
    pub inherits: bool,
    pub initial: Option<Arc<Vec<Token>>>,
}

/// What `StyleEngine::register_property` refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterError {
    /// The name is already registered from script.
    Duplicate,
    /// The name, the syntax string or the initial value is not valid.
    Syntax,
}

const CSS_WIDE: [&str; 7] = ["initial", "inherit", "unset", "revert", "revert-layer", "revert-rule", "default"];

/// Parses a syntax string (§5.1): `*`, or `|`-separated components, each a `<type>` or an
/// identifier, with an optional `+` or `#`.
pub fn parse_syntax(text: &str) -> Option<Syntax> {
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if text == "*" {
        return Some(Syntax::Universal);
    }
    let mut out = Vec::new();
    for part in text.split('|') {
        let part = part.trim_matches(|c: char| c.is_ascii_whitespace());
        let (body, multiplier) = match part.as_bytes().last() {
            Some(b'+') => (&part[..part.len() - 1], Multiplier::Space),
            Some(b'#') => (&part[..part.len() - 1], Multiplier::Comma),
            _ => (part, Multiplier::One),
        };
        let ty = if let Some(name) = body.strip_prefix('<').and_then(|b| b.strip_suffix('>')) {
            match name {
                "length" => SyntaxType::Length,
                "number" => SyntaxType::Number,
                "percentage" => SyntaxType::Percentage,
                "length-percentage" => SyntaxType::LengthPercentage,
                "color" => SyntaxType::Color,
                "image" => SyntaxType::Image,
                "url" => SyntaxType::Url,
                "integer" => SyntaxType::Integer,
                "angle" => SyntaxType::Angle,
                "time" => SyntaxType::Time,
                "resolution" => SyntaxType::Resolution,
                "transform-function" => SyntaxType::TransformFunction,
                // A list type takes no multiplier of its own.
                "transform-list" if multiplier == Multiplier::One => SyntaxType::TransformList,
                "custom-ident" => SyntaxType::CustomIdent,
                "string" => SyntaxType::String,
                _ => return None,
            }
        } else {
            match tokenize(body).as_slice() {
                [Token::Ident(word)] if !CSS_WIDE.iter().any(|k| word.eq_ignore_ascii_case(k)) => SyntaxType::Keyword(word.clone()),
                _ => return None,
            }
        };
        out.push((ty, multiplier));
    }
    Some(Syntax::Typed(out))
}

fn dimension(c: &[Token], units: &[&str]) -> bool {
    matches!(c, [Token::Dimension { unit, .. }] if units.iter().any(|u| unit.eq_ignore_ascii_case(u)))
}

fn matches_type(ty: &SyntaxType, c: &[Token]) -> bool {
    let ctx = LengthCtx::default();
    let percentage = |c: &[Token]| matches!(c, [Token::Percentage(_)]);
    match ty {
        SyntaxType::Length => parse_length(c, &ctx).is_some(),
        SyntaxType::Number => parse_number(c, &ctx).is_some(),
        SyntaxType::Percentage => percentage(c)
            || matches!(crate::calc::parse_calc(c, &ctx), Some(crate::calc::CalcVal::Lin { unit: crate::calc::CalcUnit::Percent, .. } | crate::calc::CalcVal::Node(_, crate::calc::CalcUnit::Percent, _))),
        SyntaxType::LengthPercentage => percentage(c) || crate::values::parse_length_percentage(c, &ctx).is_some(),
        SyntaxType::Color => parse_color(c, Color::BLACK).is_some(),
        SyntaxType::Image => crate::cascade::is_url(c) || crate::bg_parse::parse_background_images(c, &ctx,
            crate::ColorCtx { current: Color::BLACK, dark_mode: false }).is_some_and(|l| !ident_in(c, &["none"]) && !l.is_empty()),
        SyntaxType::Url => crate::cascade::is_url(c),
        SyntaxType::Integer => matches!(c, [Token::Number { is_integer: true, .. }])
            || (matches!(c, [Token::Function(_), ..]) && parse_number(c, &ctx).is_some()),
        SyntaxType::Angle => !matches!(c, [Token::Number { .. }]) && parse_angle(c).is_some(),
        SyntaxType::Time => dimension(c, &["s", "ms"]) || crate::calc::parse_time(c, &ctx).is_some(),
        SyntaxType::Resolution => dimension(c, &["dppx", "dpi", "dpcm", "x"]) || crate::calc::parse_resolution(c, &ctx).is_some(),
        // One function, however many operations it expands to (`translate3d()` gives two).
        SyntaxType::TransformFunction => matches!(c, [Token::Function(_), ..]) && crate::transform::transforms(c, &ctx).is_some_and(|l| !l.is_empty()),
        SyntaxType::TransformList => crate::transform::transforms(c, &ctx).is_some_and(|l| !l.is_empty()),
        SyntaxType::CustomIdent => comp_ident(c).is_some_and(|w| !CSS_WIDE.iter().any(|k| w.eq_ignore_ascii_case(k))),
        SyntaxType::String => matches!(c, [Token::String(_)]),
        SyntaxType::Keyword(word) => comp_ident(c) == Some(word.as_str()),
    }
}

/// True when `v` is a value of `s`. O(alternatives × components).
pub fn matches_syntax(s: &Syntax, v: &[Token]) -> bool {
    let Syntax::Typed(alternatives) = s else { return true };
    let v = trim(v);
    alternatives.iter().any(|(ty, multiplier)| match multiplier {
        Multiplier::One if *ty == SyntaxType::TransformList => matches_type(ty, v),
        Multiplier::One => matches!(split_components(v).as_slice(), [one] if matches_type(ty, one)),
        Multiplier::Space => {
            let parts = split_components(v);
            !parts.is_empty() && parts.iter().all(|c| matches_type(ty, c))
        }
        Multiplier::Comma => split_commas(v).iter().all(|part| matches!(split_components(part).as_slice(), [one] if matches_type(ty, one))),
    })
}

/// An initial value may not depend on the element: no `var()`, `env()` or font-relative unit (§2.1).
fn computationally_independent(v: &[Token]) -> bool {
    const RELATIVE: [&str; 10] = ["em", "rem", "ex", "rex", "ch", "rch", "cap", "ic", "lh", "rlh"];
    !contains_var(v) && !v.iter().any(|t| matches!(t, Token::Dimension { unit, .. } if RELATIVE.iter().any(|u| unit.eq_ignore_ascii_case(u))))
}

impl PropertyRule {
    /// A registration from its parts, as `CSS.registerProperty` and `@property` both check them
    /// (§2.1, §3.1): a dashed name, a valid syntax, and an initial value that matches it, is
    /// computationally independent, and is only optional for `*`.
    pub fn new(name: &str, syntax: &str, inherits: bool, initial: Option<&[Token]>) -> Option<PropertyRule> {
        if !name.starts_with("--") || name.len() < 3 {
            return None;
        }
        let syntax = parse_syntax(syntax)?;
        let initial = initial.map(trim);
        match initial {
            None if syntax != Syntax::Universal => return None,
            Some(v) if syntax != Syntax::Universal && (!matches_syntax(&syntax, v) || !computationally_independent(v)) => return None,
            // The universal syntax takes any value that is not a CSS-wide keyword.
            Some(v) if comp_ident(v).is_some_and(|w| CSS_WIDE[..6].iter().any(|k| w.eq_ignore_ascii_case(k))) || contains_var(v) => return None,
            _ => {}
        }
        let mut rule = PropertyRule { name: name.to_string(), syntax, inherits, initial: initial.map(|v| Arc::new(v.to_vec())) };
        if let Some(init) = &rule.initial {
            let computed = crate::values_fn::compute_registered_tokens(&rule, init, &LengthCtx::default(), false);
            rule.initial = Some(Arc::new(computed));
        }
        Some(rule)
    }
}

/// An `@property` rule: `prelude` is its name, `block` its descriptors. `None` when the rule is
/// invalid, which drops it (§3).
pub fn parse_property_rule(prelude: &[Token], block: &[Token]) -> Option<PropertyRule> {
    let [Token::Ident(name)] = trim_ws(prelude) else { return None };
    let (mut syntax, mut inherits, mut initial) = (None, None, None);
    for d in parse_declaration_list(block) {
        match d.name.as_str() {
            "syntax" => syntax = match trim(&d.value) { [Token::String(s)] => Some(s.clone()), _ => None },
            "inherits" => inherits = match comp_ident(trim(&d.value)) { Some("true") => Some(true), Some("false") => Some(false), _ => None },
            "initial-value" => initial = Some(d.value),
            _ => {}
        }
    }
    PropertyRule::new(name, &syntax?, inherits?, initial.as_deref())
}

/// The registered custom properties of an engine: the `@property` rules of its sheets, and under
/// them the registrations made from script, which win (§2.1).
#[derive(Clone, Debug, Default)]
pub struct Registry {
    rules: HashMap<String, (PropertyRule, bool)>,
}

impl Registry {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&PropertyRule> {
        self.rules.get(name).map(|(rule, _)| rule)
    }

    /// True when `name` was registered from script.
    pub fn is_script(&self, name: &str) -> bool {
        self.rules.get(name).is_some_and(|(_, script)| *script)
    }

    /// Drops all stylesheet `@property` rules while preserving script registrations.
    pub(crate) fn clear_sheet_rules(&mut self) {
        self.rules.retain(|_, (_, script)| *script);
    }

    /// A later `@property` of the same name replaces an earlier one, but never a script registration.
    pub(crate) fn add_rule(&mut self, rule: PropertyRule) {
        if !self.rules.get(&rule.name).is_some_and(|(_, script)| *script) {
            self.rules.insert(rule.name.clone(), (rule, false));
        }
    }

    pub(crate) fn register(&mut self, rule: PropertyRule) -> Result<(), RegisterError> {
        if self.rules.get(&rule.name).is_some_and(|(_, script)| *script) {
            return Err(RegisterError::Duplicate);
        }
        self.rules.insert(rule.name.clone(), (rule, true));
        Ok(())
    }

    /// Takes the script registrations of `from`; they replace `@property` rules of the same name.
    pub(crate) fn adopt_script(&mut self, from: &Registry) {
        for (name, entry) in from.rules.iter().filter(|(_, (_, script))| *script) {
            self.rules.insert(name.clone(), entry.clone());
        }
    }

    /// What an element whose parent has `parent` starts from, before its own declarations
    /// (§2.2): a registered name that inherits keeps the parent's value, or takes its initial
    /// value when the parent has none; one that does not inherit is back at its initial value.
    /// The declared values are resolved against this map, so a `var()` reads it too.
    ///
    /// O(registered) lookups. It is the parent's own `Arc` when no registered value changes;
    /// else a layer over it holding only the changed names, never a copy of the parent.
    pub(crate) fn base(&self, parent: &Arc<CustomProperties>) -> Arc<CustomProperties> {
        if self.rules.is_empty() {
            return Arc::clone(parent);
        }
        let mut delta = Vec::new();
        for (name, (rule, _)) in &self.rules {
            let value = if rule.inherits { parent.get(name).or(rule.initial.as_ref()) } else { rule.initial.as_ref() };
            if parent.get(name) != value {
                delta.push((Arc::from(name.as_str()), value.cloned()));
            }
        }
        CustomProperties::with_delta(Arc::clone(parent), delta)
    }
}

/// `color-scheme` (CSS Color Adjustment 1 §2): which of `light` and `dark` the element takes, in
/// the order given. Other identifiers are valid and name no scheme this engine has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColorScheme {
    pub light: bool,
    pub dark: bool,
    /// `dark` was listed before `light`.
    pub dark_first: bool,
    pub only: bool,
}

impl ColorScheme {
    /// The used scheme is dark (§2.2): the user's preference when both are listed, else the one listed.
    pub fn is_dark(self, prefers_dark: bool) -> bool {
        self.dark && (!self.light || prefers_dark)
    }

    pub(crate) fn css(self) -> String {
        let words = match (self.light, self.dark, self.dark_first) {
            (true, true, false) => "light dark",
            (true, true, true) => "dark light",
            (true, false, _) => "light",
            (false, true, _) => "dark",
            (false, false, _) => return "normal".to_string(),
        };
        if self.only { format!("only {words}") } else { words.to_string() }
    }

    fn parse(v: &[Token]) -> Option<ColorScheme> {
        if ident_in(v, &["normal"]) {
            return Some(ColorScheme::default());
        }
        let mut scheme = ColorScheme::default();
        let words: Option<Vec<&str>> = split_components(v).into_iter().map(comp_ident).collect();
        let words = words.filter(|w| !w.is_empty())?;
        for (i, word) in words.iter().enumerate() {
            match word.to_ascii_lowercase().as_str() {
                // `only` is the first or the last word, beside at least one scheme.
                "only" if !scheme.only && words.len() > 1 && (i == 0 || i == words.len() - 1) => scheme.only = true,
                "only" | "normal" | "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default" => return None,
                "light" => scheme.light = true,
                "dark" => (scheme.dark, scheme.dark_first) = (true, !scheme.light),
                _ => {}
            }
        }
        Some(scheme)
    }
}

impl Builder<'_> {
    pub(crate) fn apply_color_scheme(&mut self, id: PropId, v: &[Token]) -> bool {
        debug_assert_eq!(id, PropId::ColorScheme);
        let Some(scheme) = ColorScheme::parse(v) else { return false };
        crate::shorthand::set_inh!(self, color_scheme, scheme);
        self.dark_mode = scheme.is_dark(self.prefers_dark);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_stylesheet, CssRule};

    fn rule(css: &str) -> Option<PropertyRule> {
        parse_stylesheet(css).rules.into_iter().find_map(|r| match r { CssRule::Property(p) => Some(p), _ => None })
    }

    #[test]
    fn property_rule_validity_matrix() {
        let full = |syntax: &str, rest: &str| rule(&format!("@property --p {{ syntax: {syntax}; {rest} }}")).is_some();
        // §3: `syntax` and `inherits` are required; `initial-value` is too, unless the syntax is `*`.
        assert!(full("'<length>'", "inherits: false; initial-value: 0px"));
        assert!(full("'*'", "inherits: true"), "the universal syntax needs no initial value");
        assert!(!full("'<length>'", "inherits: false"), "a typed syntax needs an initial value");
        assert!(!full("'<length>'", "initial-value: 0px"), "inherits is required");
        assert!(!rule("@property --p { inherits: false; initial-value: 0px }").is_some(), "syntax is required");
        assert!(!full("'<length>'", "inherits: maybe; initial-value: 0px"));
        assert!(!full("<length>", "inherits: false; initial-value: 0px"), "the syntax is a string");
        assert!(!rule("@property p { syntax: '*'; inherits: false }").is_some(), "the name is a dashed ident");
        assert!(!rule("@property --a --b { syntax: '*'; inherits: false }").is_some());
        // §3.3: the initial value matches the syntax and is computationally independent.
        assert!(!full("'<length>'", "inherits: false; initial-value: red"));
        assert!(!full("'<length>'", "inherits: false; initial-value: 2em"), "em depends on the element");
        assert!(full("'<length>'", "inherits: false; initial-value: calc(1px + 2vw)"));
        assert!(!full("'<color>'", "inherits: false; initial-value: var(--other)"));
        // §5.1: the syntax grammar.
        for (syntax, value, ok) in [
            ("'<color>'", "rebeccapurple", true), ("'<length> | <percentage>'", "50%", true),
            ("'<length>+'", "1px 2px 3px", true), ("'<length>#'", "1px, 2px", true), ("'<length>#'", "1px 2px", false),
            ("'small | medium | large'", "medium", true), ("'small | medium'", "Medium", false),
            ("'<custom-ident>'", "anything", true), ("'<custom-ident>'", "inherit", false),
            ("'<integer>'", "3", true), ("'<integer>'", "3.5", false), ("'<number>'", "3.5", true),
            ("'<angle>'", "0.25turn", true), ("'<time>'", "150ms", true), ("'<resolution>'", "2dppx", true),
            ("'<transform-function>'", "rotate(10deg)", true), ("'<transform-list>'", "rotate(10deg) scale(2)", true),
            ("'<transform-function>'", "translate3d(1px, 2px, 3px)", true), ("'<transform-function>'", "none", false),
            ("'<transform-function>'", "rotate(10deg) scale(2)", false), ("'<transform-function>+'", "translate3d(1px, 2px, 3px) scale(2)", true),
            ("'<url>'", "url(a.png)", true), ("'<image>'", "linear-gradient(red, blue)", true),
            ("'<length-percentage>'", "calc(10px + 5%)", true), ("'<string>'", "'hi'", true),
        ] {
            assert_eq!(full(syntax, &format!("inherits: false; initial-value: {value}")), ok, "{syntax} with {value}");
        }
        for bad in ["''", "'<bogus>'", "'<length> |'", "'<transform-list>+'", "'initial'", "'<length>+#'", "'a b'"] {
            assert!(!full(bad, "inherits: false; initial-value: 0px"), "{bad} is not a syntax");
        }
        let parsed = rule("@property --gap { syntax: '<length> | auto'; inherits: true; initial-value: auto; unknown: 1 }").unwrap();
        assert_eq!((parsed.name.as_str(), parsed.inherits), ("--gap", true));
        assert_eq!(parsed.syntax, Syntax::Typed(vec![(SyntaxType::Length, Multiplier::One), (SyntaxType::Keyword("auto".into()), Multiplier::One)]));
    }

    #[test]
    fn color_scheme_parses_and_picks_the_used_scheme() {
        let scheme = |css: &str| ColorScheme::parse(&tokenize(css));
        assert_eq!(scheme("normal").unwrap().css(), "normal");
        assert_eq!(scheme("dark light").unwrap().css(), "dark light");
        assert_eq!(scheme("only dark").unwrap().css(), "only dark");
        assert_eq!(scheme("light only").unwrap().css(), "only light");
        assert_eq!(scheme("sepia").unwrap().css(), "normal", "an unknown scheme is valid and names nothing");
        for bad in ["only", "light normal", "inherit dark", "only only light", "light only dark", "1", ""] {
            assert!(scheme(bad).is_none(), "{bad:?}");
        }
        let used = |css: &str, prefers_dark| scheme(css).unwrap().is_dark(prefers_dark);
        assert!(used("dark", false) && !used("light", true), "a single scheme is used whatever the preference");
        assert!(used("light dark", true) && !used("light dark", false) && !used("normal", true));
    }
}
