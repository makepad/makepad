#![forbid(unsafe_code)]
//! Registered custom properties (CSS Properties and Values API 1): the `@property` rule, its
//! syntax strings, and the pass that gives a registered name its initial value and its
//! inheritance.
//!
//! Typed properties substitute their computed tokens. Universal values retain their tokens.

use crate::parser::parse_declaration_list;
use crate::shorthand::{ident_in, trim, Builder};
use crate::style::{CustomProperties, PropId};
use crate::tokenizer::{tokenize, Token};
use crate::values::{
    comp_ident, contains_var, parse_angle, parse_color, parse_length, parse_number, comma_items, components,
    only_component, LengthCtx, RelativeUnit,
};
use makepad_web_types::Color;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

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
            SyntaxType::Keyword(crate::effects::custom_ident(&tokenize(body), &[])?.to_owned())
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
        SyntaxType::Integer => matches!(c, [Token::Number { is_integer: true, .. } | Token::Integer { .. }])
            || (matches!(c, [Token::Function(_), ..]) && parse_number(c, &ctx).is_some()),
        SyntaxType::Angle => !matches!(c, [Token::Number { .. }]) && parse_angle(c).is_some(),
        SyntaxType::Time => dimension(c, &["s", "ms"]) || crate::calc::parse_time(c, &ctx).is_some(),
        SyntaxType::Resolution => crate::calc::parse_resolution(c, &ctx).is_some_and(|v| v >= 0.0 || matches!(c.first(), Some(Token::Function(_)))),
        // One function, however many operations it expands to (`translate3d()` gives two).
        SyntaxType::TransformFunction | SyntaxType::TransformList =>
            matches!(c, [Token::Function(_), ..]) && (crate::transform::transforms(c, &ctx).is_some_and(|l| !l.is_empty())
                || crate::anim::anim_transform::registered_mix(c, &ctx).is_some()),
        SyntaxType::CustomIdent => crate::effects::custom_ident(c, &[]).is_some(),
        SyntaxType::String => matches!(c, [Token::String(_)]),
        SyntaxType::Keyword(word) => comp_ident(c) == Some(word.as_str()),
    }
}

/// True when `v` is a value of `s`. O(alternatives × components).
pub fn matches_syntax(s: &Syntax, v: &[Token]) -> bool {
    let Syntax::Typed(alternatives) = s else { return true };
    matching_type(alternatives, v).is_some()
}

/// The first matching alternative determines the computed type, including literal keywords.
pub(crate) fn matching_type<'a>(alternatives: &'a [(SyntaxType, Multiplier)], v: &[Token]) -> Option<&'a (SyntaxType, Multiplier)> {
    let v = trim(v);
    alternatives.iter().find(|(ty, multiplier)| match multiplier {
        Multiplier::One if *ty == SyntaxType::TransformList => matches_type(ty, v),
        Multiplier::One => only_component(v).is_some_and(|one| matches_type(ty, one)),
        Multiplier::Space => !v.is_empty() && components(v).all(|part| matches_type(ty, part)),
        Multiplier::Comma => comma_items(v).all(|part| {
            only_component(part).is_some_and(|one| matches_type(ty, one))
        }),
    })
}

/// An initial value may not depend on the element: no `var()`, `env()` or font-relative unit (§2.1).
fn computationally_independent(v: &[Token]) -> bool {
    const RELATIVE: [&str; 16] = ["em", "rem", "ex", "rex", "ch", "rch", "cap", "ic", "lh", "rlh",
        "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax"];
    !contains_var(v) && !crate::tree_count::needs_element(v)
        && !v.iter().any(|t| matches!(t, Token::Dimension { unit, .. } if RELATIVE.iter().any(|u| unit.eq_ignore_ascii_case(u))))
}

fn uses_viewport_units(v: &[Token]) -> bool {
    v.iter().any(|t| RelativeUnit::of_token(t) == Some(RelativeUnit::Viewport))
}

impl PropertyRule {
    /// A registration from its parts, as `CSS.registerProperty` and `@property` both check them
    /// (§2.1, §3.1): a dashed name, a valid syntax, and, when present, an independent
    /// initial value matching the syntax. Omission gives the guaranteed-invalid value.
    pub fn new(name: &str, syntax: &str, inherits: bool, initial: Option<&[Token]>) -> Option<PropertyRule> {
        Self::from_syntax(name, parse_syntax(syntax)?, inherits, initial)
    }

    fn from_syntax(name: &str, syntax: Syntax, inherits: bool, initial: Option<&[Token]>) -> Option<PropertyRule> {
        if !name.starts_with("--") || name.len() < 3 {
            return None;
        }
        const EMPTY: &[Token] = &[Token::Whitespace];
        let initial = initial.map(trim).map(|v| if v.is_empty() { EMPTY } else { v });
        if initial.is_some_and(|v| !valid_initial(&syntax, v)) { return None; }
        let mut rule = PropertyRule { name: name.to_string(), syntax, inherits, initial: initial.map(|v| Arc::new(v.to_vec())) };
        // Viewport-relative initial values compute where they are applied.
        if let Some(init) = rule.initial.as_ref().filter(|v| !uses_viewport_units(v)) {
            let computed = crate::values_fn::compute_registered_tokens(&rule, init, &LengthCtx::default(), crate::ColorCtx { current: Color::BLACK, dark_mode: false });
            rule.initial = Some(Arc::new(computed));
        }
        Some(rule)
    }
}

fn valid_initial(syntax: &Syntax, value: &[Token]) -> bool {
    crate::values::valid_declaration_value(value, false)
        && (*syntax == Syntax::Universal || (matches_syntax(syntax, value) && computationally_independent(value)))
        && !crate::shorthand::is_css_wide_tokens(value) && !contains_var(value)
}

/// The cascade needs the parsed grammar. CSSOM also retains its spelling and
/// the specified initial value, including an explicitly empty one.
struct Descriptors<'a> {
    name: &'a str,
    syntax: Syntax,
    spelling: Option<String>,
    inherits: bool,
    initial: Option<Vec<Token>>,
}

fn descriptors<'a>(prelude: &'a [Token], block: &[Token]) -> Option<Descriptors<'a>> {
    let name = crate::values::dashed_ident(trim(prelude))?;
    let mut parts = Descriptors { name, syntax: Syntax::Universal, spelling: None, inherits: true, initial: None };
    for mut d in parse_declaration_list(block) {
        match d.name.as_str() {
            "syntax" => if let [Token::String(s)] = d.value.as_mut_slice() {
                if let Some(valid) = parse_syntax(s) {
                    parts.syntax = valid;
                    parts.spelling = Some(std::mem::take(s));
                }
            },
            "inherits" => if let Some(word) = crate::shorthand::keyword_in(&d.value, &["true", "false"]) {
                parts.inherits = word == "true";
            },
            // Validate only the winner, against the final syntax.
            "initial-value" => parts.initial = Some(d.value),
            _ => {}
        }
    }
    Some(parts)
}

/// An `@property` rule: `prelude` is its name, `block` its descriptors. `None` when the rule is
/// invalid, which drops it (§3).
pub fn parse_property_rule(prelude: &[Token], block: &[Token]) -> Option<PropertyRule> {
    let d = descriptors(prelude, block)?;
    PropertyRule::from_syntax(d.name, d.syntax, d.inherits, d.initial.as_deref())
}

/// The specified (uncomputed) descriptors of a `CSSPropertyRule`.
pub struct PropertyDescriptors {
    pub name: String,
    pub syntax: String,
    pub inherits: bool,
    pub initial: Option<String>,
}

impl PropertyDescriptors {
    pub fn parse(prelude: &[Token], block: &[Token]) -> Option<Self> {
        let d = descriptors(prelude, block)?;
        if d.initial.as_ref().is_some_and(|v| !v.is_empty() && !valid_initial(&d.syntax, v)) { return None; }
        let initial = d.initial.map(|v| crate::tokenizer::serialize(&v).trim().to_owned());
        Some(Self { name: d.name.into(), syntax: d.spelling.unwrap_or_else(|| "*".into()), inherits: d.inherits, initial })
    }
}

/// The registered custom properties of an engine: the `@property` rules of its sheets, and under
/// them the registrations made from script, which win (§2.1).
#[derive(Clone, Debug, Default)]
pub struct Registry {
    /// Mixin definitions visible from this tree.
    pub(crate) mixins: crate::mixin::Exports,
    /// The `@position-try` rules visible from this tree.
    pub(crate) try_rules: Option<Arc<crate::TryRules>>,
    /// Tree-scoped `@counter-style` rules and the scopes they can see.
    pub(crate) counter_styles: Option<Arc<crate::counter_style::Styles>>,
    /// The `@function` rules in scope.
    pub(crate) functions: crate::function::Functions,
    rules: HashMap<String, (PropertyRule, bool)>,
    /// Mixin parameters have unique names, inherit and have no initial value.
    /// Keep them out of the per-element scan for registered initial values.
    pub(crate) parameters: HashMap<String, PropertyRule>,
    /// What the initial values read of an element (`INITIAL_*`), built on first use; every
    /// change of the rules drops it.
    reads: OnceLock<u8>,
}

/// An initial value calls `attr()`.
const INITIAL_ATTR_FN: u8 = 1 << 0;
/// An initial value calls `sibling-index()`, `sibling-count()`, `random()` or `random-item()`.
const INITIAL_SIBLING_FN: u8 = 1 << 1;

impl Registry {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.parameters.is_empty()
    }

    pub(crate) fn viewport_initial(&self) -> bool {
        self.rules.values().any(|(rule, _)| rule.initial.as_deref().is_some_and(|v| uses_viewport_units(v)))
    }

    /// Registered initial values are kept as tokens, so a `var()` that reaches one substitutes
    /// its functions against the element that reads it.
    fn initial_reads(&self) -> u8 {
        *self.reads.get_or_init(|| {
            self.rules.values().filter_map(|(rule, _)| rule.initial.as_deref()).fold(0, |reads, v| {
                reads
                    | if crate::share_meta::has_attr_fn(v) { INITIAL_ATTR_FN } else { 0 }
                    | if crate::tree_count::needs_element(v) { INITIAL_SIBLING_FN } else { 0 }
            })
        })
    }

    /// True when an initial value calls `attr()`: an element (and every element that inherits
    /// the value unchanged) can read its own attributes through it.
    pub fn has_attr_fn(&self) -> bool {
        self.initial_reads() & INITIAL_ATTR_FN != 0
    }

    /// True when an initial value or custom function reads an element's sibling position or identity.
    pub fn has_sibling_fn(&self) -> bool {
        self.functions.reads_tree() || self.initial_reads() & INITIAL_SIBLING_FN != 0
    }

    pub fn get(&self, name: &str) -> Option<&PropertyRule> {
        if name.starts_with(crate::mixin::PRIVATE) {
            return self.parameters.get(name);
        }
        self.rules.get(name).map(|(rule, _)| rule)
    }

    /// Author and script registrations in no particular order. As with
    /// custom property enumeration, private mixin names stay internal.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.rules.keys().map(String::as_str).filter(|name| !name.starts_with(crate::mixin::PRIVATE))
    }

    /// True when `name` was registered from script.
    pub fn is_script(&self, name: &str) -> bool {
        self.rules.get(name).is_some_and(|(_, script)| *script)
    }

    /// Drops all stylesheet `@property` rules while preserving script registrations.
    pub(crate) fn clear_sheet_rules(&mut self) {
        self.reads.take();
        self.parameters.clear();
        self.rules.retain(|_, (_, script)| *script);
    }

    /// A later `@property` of the same name replaces an earlier one, but never a script registration.
    pub(crate) fn add_rule(&mut self, rule: PropertyRule) {
        if rule.name.starts_with(crate::mixin::PRIVATE) {
            self.parameters.insert(rule.name.clone(), rule);
            return;
        }
        if !self.rules.get(&rule.name).is_some_and(|(_, script)| *script) {
            self.reads.take();
            self.rules.insert(rule.name.clone(), (rule, false));
        }
    }

    pub(crate) fn register(&mut self, rule: PropertyRule) -> Result<(), RegisterError> {
        if self.rules.get(&rule.name).is_some_and(|(_, script)| *script) {
            return Err(RegisterError::Duplicate);
        }
        self.reads.take();
        self.rules.insert(rule.name.clone(), (rule, true));
        Ok(())
    }

    /// Takes the script registrations of `from`; they replace `@property` rules of the same name.
    pub(crate) fn adopt_script(&mut self, from: &Registry) {
        self.reads.take();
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
    pub(crate) fn base(&self, parent: &Arc<CustomProperties>, ctx: &LengthCtx) -> Arc<CustomProperties> {
        if self.rules.is_empty() {
            return Arc::clone(parent);
        }
        let mut delta = Vec::new();
        for (name, (rule, _)) in &self.rules {
            let inherited = if rule.inherits { parent.get(name) } else { None };
            let computed = match (&inherited, &rule.initial) {
                (None, Some(init)) if uses_viewport_units(init) => {
                    Some(Arc::new(crate::values_fn::compute_registered_tokens(rule, init, ctx, crate::ColorCtx { current: Color::BLACK, dark_mode: false })))
                }
                _ => None,
            };
            let value = inherited.or(computed.as_ref()).or(rule.initial.as_ref());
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
    /// The viewport's choice when both schemes are supported. Paint has
    /// no viewport preferences of its own.
    pub prefers_dark: bool,
}

impl ColorScheme {
    /// The used scheme is dark (§2.2): the user's preference when both are listed, else the one listed.
    pub fn is_dark(self, prefers_dark: bool) -> bool {
        self.dark && (!self.light || prefers_dark)
    }

    pub fn system_color(self, name: &str) -> Option<Color> {
        crate::color::named_color_ctx(name, self.is_dark(self.prefers_dark))
    }

    pub(crate) fn css(self) -> String {
        let words = match (self.light, self.dark, self.dark_first) {
            (true, true, false) => "light dark",
            (true, true, true) => "dark light",
            (true, false, _) => "light",
            (false, true, _) => "dark",
            (false, false, _) => return "normal".to_string(),
        };
        if self.only { format!("{words} only") } else { words.to_string() }
    }

    // The flags alone represent the common case. Keep CSS text only for
    // custom names or repetitions which the used scheme cannot represent.
    fn parse(v: &[Token]) -> Option<(ColorScheme, Option<String>)> {
        if ident_in(v, &["normal"]) {
            return Some((ColorScheme::default(), None));
        }
        let mut scheme = ColorScheme::default();
        let words: Option<Vec<&str>> = components(v).map(comp_ident).collect();
        let mut words = words.filter(|w| !w.is_empty())?;
        let count = words.len();
        let mut extended = false;
        for (i, word) in words.iter_mut().enumerate() {
            match word.to_ascii_lowercase().as_str() {
                // `only` is the first or the last word, beside at least one scheme.
                "only" if !scheme.only && count > 1 && (i == 0 || i == count - 1) => {
                    *word = "only";
                    scheme.only = true;
                }
                "only" | "normal" | "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "revert-rule" | "default" => return None,
                "light" => {
                    *word = "light";
                    extended |= scheme.light;
                    scheme.light = true;
                }
                "dark" => {
                    *word = "dark";
                    extended |= scheme.dark;
                    if !scheme.dark { scheme.dark_first = !scheme.light; }
                    scheme.dark = true;
                }
                _ => extended = true,
            }
        }
        if words[0] == "only" { words.rotate_left(1); }
        let text = extended.then(|| words.iter().map(|w| crate::cssom::css_escape(w)).collect::<Vec<_>>().join(" "));
        Some((scheme, text))
    }

    pub(crate) fn specified(v: &[Token]) -> Option<String> {
        let (scheme, css) = Self::parse(v)?;
        Some(css.unwrap_or_else(|| scheme.css()))
    }
}

impl Builder<'_> {
    pub(crate) fn apply_color_scheme(&mut self, id: PropId, v: &[Token]) -> bool {
        debug_assert_eq!(id, PropId::ColorScheme);
        let Some((mut scheme, css)) = ColorScheme::parse(v) else { return false };
        scheme.prefers_dark = scheme.light && scheme.dark && self.prefers_dark;
        if css.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.extra(id).is_some()) {
            let ext = Arc::make_mut(&mut self.inherited).ext.get_or_insert_with(Default::default);
            Arc::make_mut(ext).set_extra(id, css);
        }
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
    fn registered_names_include_script_rules_and_exclude_mixin_parameters() {
        let mut registry = Registry::default();
        let mut r = rule("@property --sheet { syntax: '<number>'; inherits: false; initial-value: 0 }").unwrap();
        registry.add_rule(r.clone());
        r.name = "--script".to_string();
        registry.register(r.clone()).unwrap();
        r.name = format!("{}weight", crate::mixin::PRIVATE);
        registry.add_rule(r);
        let mut names: Vec<_> = registry.names().collect();
        names.sort_unstable();
        assert_eq!(names, ["--script", "--sheet"]);
    }

    #[test]
    fn viewport_initial_values_and_font_unit_cycles() {
        use crate::ua::tests::{read, El};
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@property --w { syntax: '<length>'; inherits: false; initial-value: 10vw; } \
             @property --em { syntax: '<length>'; inherits: false; initial-value: 0px; }"));
        let vp = crate::ViewportCtx { width: 400.0, ..Default::default() };
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), vp);
        assert_eq!(read(&style("width: var(--w)"), "width"), "40px");
        // `font-size` cannot read a value that depends on the font size it sets.
        assert_eq!(read(&style("--em: 2em; font-size: var(--em)"), "font-size"), "16px");
        assert_eq!(read(&style("--em: 20px; font-size: var(--em)"), "font-size"), "20px");
        let through_alias = style("--em: 2em; --alias: var(--em); --a: var(--alias);
            font-size: var(--a); width: var(--alias, 5px); height: var(--em, 8px)");
        assert_eq!(read(&through_alias, "font-size"), "16px");
        assert_eq!(read(&through_alias, "width"), "5px");
        assert_eq!(read(&through_alias, "height"), "0px");
        let unused = style("--em: 2em; --size: 20px; font-size: var(--size, var(--em)); width: var(--em)");
        assert_eq!(read(&unused, "font-size"), "20px");
        assert_eq!(read(&unused, "width"), "40px");
    }

    #[test]
    fn numeric_font_math_uses_parent_metrics_only_on_font_dependencies() {
        use crate::ua::tests::{read, El};
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@property --n { syntax: '<number>'; inherits: false; initial-value: 0 }
             @property --m { syntax: '<number>'; inherits: false; initial-value: 0 }
             html { font-size: 30px }
             div { --n: calc(1em / 1px); --m: calc(1em / 1px);
                   font-size: calc(2px * var(--n)); width: calc(1px * var(--m)); }"));
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        let child = engine.compute_style(El("div"), Some(&root), &[], Default::default());
        assert_eq!(read(&child, "font-size"), "60px");
        assert_eq!(read(&child, "--n"), "30");
        assert_eq!(read(&child, "--m"), "60");
        assert_eq!(read(&child, "width"), "60px");
    }

    #[test]
    fn font_cycle_invalidates_only_the_active_path() {
        use crate::ua::tests::{read, El};
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@property --x { syntax: '<length>'; inherits: false; initial-value: 3px; }"));
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let cycle = style("--x: 2em; --y: var(--x); font-size: var(--y); width: var(--x); height: var(--y, 5px)");
        assert_eq!(read(&cycle, "font-size"), "16px");
        assert_eq!(read(&cycle, "width"), "3px");
        assert_eq!(read(&cycle, "height"), "5px");
        let inactive = style("--x: 2em; --y: 10px; font-size: var(--y, var(--x)); width: var(--x)");
        assert_eq!(read(&inactive, "width"), "20px");
        let scaled = style("font-size: 10px; --x: 2em; line-height: var(--x); width: 3lh");
        assert_eq!(read(&scaled, "line-height"), "20px");
        assert_eq!(read(&scaled, "width"), "60px");
        let metric = style("font-size: 40px; --x: 2em; font-weight: calc(var(--x) / 1px); width: var(--x)");
        assert_eq!(read(&metric, "font-weight"), "32");
        assert_eq!(read(&metric, "width"), "32px");
        let overridden = style("--x: 2lh; line-height: var(--x); line-height: 12px; width: var(--x); height: var(--x); height: 7px");
        assert_eq!(read(&overridden, "width"), "24px");
        assert_eq!(read(&overridden, "height"), "7px");
    }

    #[test]
    fn custom_integer_digits_survive_until_the_consuming_property() {
        use crate::ua::tests::{read, El};
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@property --n { syntax: '<integer>'; inherits: false; initial-value: 0 }"));
        for (number, used) in [("16777217", "16777217"), ("1111111111111111111111111", "2147483647"),
            ("-4294967297", "-2147483648")] {
            let css = format!("--raw:{number}; --n:var(--raw); z-index:var(--n)");
            let s = engine.compute_style(El("div"), None, &crate::parse_inline_style(&css), Default::default());
            assert_eq!(read(&s, "--raw"), number);
            assert_eq!(read(&s, "--n"), number);
            assert_eq!(read(&s, "z-index"), used);
        }
        assert_eq!(crate::get_inline_property("line-height:-0", "line-height"), "0");
    }

    #[test]
    fn registered_values_preserve_function_lists_and_first_matching_type() {
        use crate::ua::tests::{read, El};
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "@property --t { syntax: '<transform-list>'; inherits: false; initial-value: scale(calc(2 + 1)); }
             @property --c { syntax: 'plum | <color>'; inherits: false; initial-value: plum; }"));
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let initial = style("");
        assert_eq!(read(&initial, "--t"), "scale(3)");
        assert_eq!(read(&initial, "--c"), "plum");
        let used = style("font-size: 10px; --t: translateX(2em) rotate(.25turn); color: blue; --c: currentcolor");
        assert_eq!(read(&used, "--t"), "translateX(20px) rotate(90deg)");
        assert_eq!(read(&used, "--c"), "rgb(0, 0, 255)");
        for bad in [")", "a;b", "a!", "([)]"] {
            assert!(PropertyRule::new("--x", "*", false, Some(&tokenize(bad))).is_none());
        }
    }

    #[test]
    fn property_rule_validity_matrix() {
        let full = |syntax: &str, rest: &str| rule(&format!("@property --p {{ syntax: {syntax}; {rest} }}")).is_some();
        // §3: invalid descriptors leave their previous value, or their default.
        assert!(full("'<length>'", "inherits: false; initial-value: 0px"));
        assert!(full("'*'", "inherits: true"), "the universal syntax needs no initial value");
        let typed = rule("@property --p { syntax: '<length>'; inherits: false }").unwrap();
        assert_eq!(typed.syntax, parse_syntax("<length>").unwrap());
        assert!(!typed.inherits && typed.initial.is_none());
        assert!(rule("@property --p { syntax: '<length>'; initial-value: 0px }").unwrap().inherits);
        assert!(rule("@property --p { syntax: '<length>'; inherits: maybe; initial-value: 0px }").unwrap().inherits);
        for syntax in ["", "syntax: <length>;"] {
            let default = rule(&format!("@property --p {{ {syntax} inherits: false; initial-value: 0px }}")).unwrap();
            assert_eq!(default.syntax, Syntax::Universal);
            assert!(!default.inherits);
        }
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
            assert!(parse_syntax(bad.trim_matches('\'')).is_none(), "{bad} is not a syntax");
            let parsed = rule(&format!("@property --p {{ syntax: {bad}; inherits: false; initial-value: 0px }}")).unwrap();
            assert_eq!(parsed.syntax, Syntax::Universal);
        }
        let parsed = rule("@property --gap { syntax: '<length> | auto'; inherits: true; initial-value: auto; unknown: 1 }").unwrap();
        assert_eq!((parsed.name.as_str(), parsed.inherits), ("--gap", true));
        assert_eq!(parsed.syntax, Syntax::Typed(vec![(SyntaxType::Length, Multiplier::One), (SyntaxType::Keyword("auto".into()), Multiplier::One)]));
    }

    #[test]
    fn property_descriptors_keep_last_valid_syntax_but_check_only_final_initial() {
        let parsed = rule(r"@property --tab\9 tab {
            syntax: '<length>'; syntax: '<unknown>'; inherits: FALSE; inherits: nope;
            initial-value: red; initial-value: 2in; }").unwrap();
        assert_eq!(parsed.name, "--tab\ttab");
        assert_eq!(parsed.syntax, parse_syntax("<length>").unwrap());
        assert!(!parsed.inherits);
        assert_eq!(parsed.initial.as_deref(), Some(&tokenize("192px")));
        let cssom = |body: &str| PropertyDescriptors::parse(&tokenize("--a"), &tokenize(body));
        let parts = cssom("syntax:' <length> '; syntax:'<unknown>'; inherits: FALSE; initial-value:2in").unwrap();
        assert_eq!(parts.syntax, " <length> ");
        assert!(!parts.inherits);
        assert_eq!(parts.initial.as_deref(), Some("2in"));
        assert!(cssom("syntax:'<length>'; initial-value:red").is_none());
        assert_eq!(cssom("syntax:'<length>'; initial-value:").unwrap().initial.as_deref(), Some(""));
        assert_eq!(cssom("syntax:'<length>'").unwrap().initial, None);
        assert!(rule("@property --p {syntax:'<length>'; initial-value:0px; initial-value:red}").is_none());
        assert!(rule("@property --p {syntax:'<length>'; initial-value:0px; initial-value: }").is_none());
        let empty = rule("@property --p { initial-value: red; initial-value: ; }").unwrap();
        assert_eq!(empty.initial.as_deref(), Some(&vec![Token::Whitespace]));
        assert!(empty.inherits);
        assert_eq!(empty.syntax, Syntax::Universal);
    }

    #[test]
    fn color_adjustment_inherits_and_preserves_the_scheme_list() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let css = "color-scheme: only dark Sepia light dark; forced-color-adjust: preserve-parent-color; color-adjust: exact";
        assert_eq!(crate::cssom::get_inline_property(css, "color-scheme"), "dark Sepia light dark only");
        let parent = engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let child = |s: &str| engine.compute_style(El("span"), Some(&parent), &crate::parse_inline_style(s), Default::default());
        assert_eq!(read(&child(""), "color-scheme"), "dark Sepia light dark only");
        assert_eq!(read(&child("color-scheme: normal"), "color-scheme"), "normal");
        assert_eq!(read(&child(r"color-scheme: a\ b light"), "color-scheme"), r"a\ b light");
        assert_eq!(read(&child("color-scheme: blue; color-scheme: inherit"), "color-scheme"), "dark Sepia light dark only");
        assert_eq!(read(&child(""), "forced-color-adjust"), "preserve-parent-color");
        assert_eq!(read(&child(""), "print-color-adjust"), "exact");
        assert_eq!(read(&child("print-color-adjust: initial"), "color-adjust"), "economy");
        assert!(crate::validate_declaration("forced-color-adjust", "exact").is_none());
    }

    #[test]
    fn adjustment_animation_flips_the_scheme_and_custom_names_at_half() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |s: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(s), Default::default());
        let a = style("color-scheme: light; color: initial");
        let b = style("color-scheme: dark blue; color: initial; forced-color-adjust: none");
        assert_eq!(read(&a, "color"), "rgb(0, 0, 0)");
        assert_eq!(read(&b, "color"), "rgb(255, 255, 255)");
        let mut out = b.clone();
        for t in [0.4, 0.5] {
            for id in [PropId::ColorScheme, PropId::ForcedColorAdjust] {
                assert!(crate::prop_differs(id, &a, &b));
                assert!(!crate::is_interpolable_pair(id, &a, &b));
                crate::interpolate_property(id, &a, &b, t, &mut out);
                assert_eq!(read(&out, id.name()), read(if t < 0.5 { &a } else { &b }, id.name()));
            }
            assert_eq!(out.inherited.color_scheme.is_dark(false), t >= 0.5);
        }
    }

    #[test]
    fn color_scheme_parses_and_picks_the_used_scheme() {
        let scheme = |css: &str| ColorScheme::parse(&tokenize(css)).map(|(s, _)| s);
        assert_eq!(scheme("normal").unwrap().css(), "normal");
        assert_eq!(scheme("dark light").unwrap().css(), "dark light");
        assert_eq!(scheme("only dark").unwrap().css(), "dark only");
        assert_eq!(scheme("light only").unwrap().css(), "light only");
        assert_eq!(scheme("sepia").unwrap().css(), "normal", "an unknown scheme is valid and names nothing");
        for bad in ["only", "light normal", "inherit dark", "only only light", "light only dark", "1", ""] {
            assert!(scheme(bad).is_none(), "{bad:?}");
        }
        let used = |css: &str, prefers_dark| scheme(css).unwrap().is_dark(prefers_dark);
        assert!(used("dark", false) && !used("light", true), "a single scheme is used whatever the preference");
        assert!(used("light dark", true) && !used("light dark", false) && !used("normal", true));
    }
}
