#![forbid(unsafe_code)]
//! CSS Values 5 `random()` / `random-item()` (§10.6, §10.7): the
//! `<random-value-sharing>` key, its parse-time canonical form
//! (`ua-<property>-<n>`), and the deterministic per-element base value.
//!
//! The base value of a key is SplitMix64 over (name, element identity when
//! element-scoped), so the same key on the same element always draws the same
//! number across style recalcs, and `random()` and `random-item()` with the same
//! named key share it.

use crate::shorthand::trim;
use crate::tokenizer::{block_end, serialize, Token};
use crate::values::LengthCtx;
use crate::SelectorElement;
use std::cell::RefCell;

/// Which caching-name the key derives from the property it is declared in.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum RandomScope {
    /// No ua name: a `<dashed-ident>` alone, or a bare `element-scoped`.
    #[default]
    None,
    /// `auto` or an omitted key: `element-scoped ua-<property>-<n>`.
    Auto,
    /// `property-scoped`: `ua-<property>`.
    Property,
    /// `property-index-scoped`: `ua-<property>-<n>`.
    PropertyIndex,
    /// An explicit `<random-ua-ident>`.
    Ua(String),
}

/// A parsed `<random-value-sharing>` (also `random-item()`'s `<random-key>`).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RandomSharing {
    pub(crate) dashed: Option<String>,
    pub(crate) element_scoped: bool,
    pub(crate) scope: RandomScope,
    /// `fixed <number [0,1]>`: the base value itself, and whether it was a math function.
    pub(crate) fixed: Option<(f64, bool)>,
}

impl RandomSharing {
    fn omitted() -> Self {
        Self { scope: RandomScope::Auto, element_scoped: true, ..Self::default() }
    }
}

fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn hash_str(h: u64, s: &str) -> u64 {
    s.bytes().fold(splitmix64(h ^ s.len() as u64), |h, b| splitmix64(h ^ u64::from(b)))
}

/// A stable identity for `el` within its document: the chain of sibling
/// indices from the element up to the root. Only computed for elements whose
/// declarations use `random()` / `random-item()`.
pub(crate) fn element_key<E: SelectorElement>(el: E) -> u64 {
    let mut h = 0x243F_6A88_85A3_08D3;
    let mut cur = Some(el);
    while let Some(e) = cur {
        let idx = std::iter::successors(e.prev_element_sibling(), |s| s.prev_element_sibling()).count();
        h = splitmix64(h ^ (idx as u64 + 1));
        cur = e.parent_element();
    }
    h
}

#[derive(Default)]
struct Property {
    name: String,
    items: u32,
    early: u32,
    calls: u32,
}

thread_local! {
    static PROP_SCOPE: RefCell<Option<Property>> = const { RefCell::new(None) };
}

/// Names the property during arbitrary substitution and numbers its
/// random-item(), early random() and custom function calls independently.
pub(crate) struct PropScope(Option<Property>);

/// A typed custom function evaluates against a hypothetical element for
/// this invocation. Keep it stable across recomputations of the declaration.
pub(crate) fn invocation_key() -> u64 {
    let element = crate::values::unit_extras().random_element.unwrap_or(0);
    PROP_SCOPE.with(|s| {
        let mut scope = s.borrow_mut();
        let Some(prop) = scope.as_mut() else { return element };
        prop.calls += 1;
        splitmix64(hash_str(element, &prop.name) ^ u64::from(prop.calls))
    })
}

impl PropScope {
    pub(crate) fn enter(name: &str) -> Self {
        let lower = crate::values::lowercase(name);
        let name = if name.starts_with("--") { name } else { crate::prop_id::canonical_property(&lower) };
        Self(PROP_SCOPE.with(|s| s.replace(Some(Property { name: name.to_owned(), ..Default::default() }))))
    }
}

/// Enters `name`'s scope when `tokens` hold a function whose substitution may
/// evaluate a `random()` or `random-item()` that needs the property's name.
pub(crate) fn scope_for(name: &str, tokens: &[Token]) -> Option<PropScope> {
    tokens.iter().any(|t| matches!(t, Token::Function(f)
        if f.starts_with("--") || ["random-item", "random", "ident", "attr", "if"].iter().any(|k| f.eq_ignore_ascii_case(k))))
        .then(|| PropScope::enter(name))
}

/// Names the `random()`s that substitution evaluates early (inside `ident()`, a typed
/// `attr()` or an `if()` condition or branch) `ua-early-<property>-<n>`, counted across the
/// whole property.
pub(crate) fn canonicalize_early(tokens: &mut Vec<Token>) {
    PROP_SCOPE.with(|s| {
        if let Some(Property { name: prop, early, .. }) = s.borrow_mut().as_mut() {
            canonicalize_random_from(&format!("early-{prop}"), tokens, early);
        }
    });
}

pub(crate) fn contains_random(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("random")))
}

/// `tokens` with their `random()`s named early, borrowed unchanged when there is none.
pub(crate) fn named_early(tokens: &[Token]) -> std::borrow::Cow<'_, [Token]> {
    if !contains_random(tokens) {
        return std::borrow::Cow::Borrowed(tokens);
    }
    let mut owned = tokens.to_vec();
    canonicalize_early(&mut owned);
    std::borrow::Cow::Owned(owned)
}

impl Drop for PropScope {
    fn drop(&mut self) {
        PROP_SCOPE.with(|s| *s.borrow_mut() = self.0.take());
    }
}

/// The base value in `[0, 1)` (or the clamped `fixed` value) for `sharing`.
/// `anon` names a key whose `ua-` name was never canonicalized (a `random()`
/// that reached the property through an unregistered custom property).
pub(crate) fn base_value(sharing: &RandomSharing, element: Option<u64>, ua: Option<&str>) -> f64 {
    if let Some((v, _)) = sharing.fixed {
        return if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
    }
    let mut h = 0x5851_F42D_4C95_7F2D;
    if let Some(d) = &sharing.dashed {
        h = hash_str(h ^ 1, d);
    }
    let ua = match &sharing.scope {
        RandomScope::Ua(s) => Some(s.as_str()),
        RandomScope::None => None,
        _ => ua,
    };
    if let Some(u) = ua {
        h = hash_str(h ^ 2, u);
    }
    if sharing.element_scoped {
        h = splitmix64(h ^ element.unwrap_or(0));
    }
    (splitmix64(h) >> 11) as f64 / (1u64 << 53) as f64
}

/// The value `random()` picks for `[lo, hi]` by `step` (§10.6.2), NaN when undefined.
pub(crate) fn random_value(lo: f64, hi: f64, step: Option<f64>, u: f64) -> f64 {
    if lo.is_nan() || hi.is_nan() || step.is_some_and(f64::is_nan) {
        return f64::NAN;
    }
    if hi <= lo {
        return lo;
    }
    let range = hi - lo;
    if range.is_infinite() {
        return f64::NAN;
    }
    match step.filter(|s| *s > 0.0) {
        Some(s) => {
            let n = (range / s).floor();
            if n.is_infinite() {
                return f64::NAN;
            }
            let k = (u * (n + 1.0)).floor().min(n);
            if k == 0.0 { lo } else { lo + k * s }
        }
        None => lo + u * range,
    }
}

fn is_sharing_word(w: &str) -> bool {
    w.starts_with("--")
        || w.len() > 3 && w[..3].eq_ignore_ascii_case("ua-")
        || ["auto", "fixed", "element-scoped", "property-scoped", "property-index-scoped"]
            .iter().any(|k| w.eq_ignore_ascii_case(k))
}

/// Parses a `<random-value-sharing>` from the tokens before the first comma.
pub(crate) fn parse_sharing(t: &[Token]) -> Option<RandomSharing> {
    let t = trim(t);
    let mut out = RandomSharing::default();
    let (mut auto, mut any) = (false, false);
    let mut i = 0;
    while i < t.len() {
        match &t[i] {
            Token::Whitespace => {}
            Token::Ident(w) if w.eq_ignore_ascii_case("fixed") => {
                if any {
                    return None;
                }
                let rest = trim(&t[i + 1..]);
                let v = match rest {
                    [Token::Number { value, .. }] => (f64::from(*value), false),
                    [Token::Function(_), ..] => {
                        (f64::from(crate::calc::parse_number(rest, &LengthCtx::default())?), true)
                    }
                    _ => return None,
                };
                if !(0.0..=1.0).contains(&v.0) && !v.1 {
                    return None;
                }
                out.fixed = Some(v);
                return Some(out);
            }
            Token::Ident(w) if w.eq_ignore_ascii_case("auto") => {
                if any {
                    return None;
                }
                auto = true;
            }
            Token::Ident(w) if w.eq_ignore_ascii_case("element-scoped") => {
                if auto || std::mem::replace(&mut out.element_scoped, true) {
                    return None;
                }
            }
            Token::Ident(w) if w.starts_with("--") => {
                if auto || out.dashed.replace(w.to_string()).is_some() {
                    return None;
                }
            }
            Token::Ident(w) => {
                let scope = if w.eq_ignore_ascii_case("property-scoped") {
                    RandomScope::Property
                } else if w.eq_ignore_ascii_case("property-index-scoped") {
                    RandomScope::PropertyIndex
                } else if w.len() > 3 && w[..3].eq_ignore_ascii_case("ua-") {
                    RandomScope::Ua(w.to_string())
                } else {
                    return None;
                };
                if auto || out.scope != RandomScope::None {
                    return None;
                }
                out.scope = scope;
            }
            _ => return None,
        }
        any = true;
        i += 1;
    }
    if !any || auto {
        return Some(RandomSharing::omitted());
    }
    Some(out)
}

/// Whether a `random()` argument list opens with a `<random-value-sharing>`.
fn leads_with_sharing(args: &[Token]) -> bool {
    matches!(trim(args).first(), Some(Token::Ident(w)) if is_sharing_word(w))
}

/// Takes the optional `<random-value-sharing> ,` at `*pos` of a `random()` argument list.
pub(crate) fn take_sharing(t: &[Token], fn_at: usize, pos: &mut usize) -> Option<RandomSharing> {
    let end = block_end(t, fn_at).min(t.len());
    let args = &t[*pos..end];
    if !leads_with_sharing(args) {
        return Some(RandomSharing::omitted());
    }
    let comma = crate::values::split_var_args(args).0.len();
    if comma >= args.len() {
        return None;
    }
    let sharing = parse_sharing(&args[..comma])?;
    *pos += comma + 1;
    Some(sharing)
}

/// The specified-value text of a parsed key (`""` when omitted), formatting numbers with `num`.
pub(crate) fn sharing_css(s: &RandomSharing, num: impl Fn(f64) -> String) -> String {
    if let Some((v, is_fn)) = s.fixed {
        return if is_fn { format!("fixed calc({})", num(v)) } else { format!("fixed {}", num(v)) };
    }
    let scope = match &s.scope {
        RandomScope::Auto => return String::new(),
        RandomScope::Ua(u) => Some(u.as_str()),
        RandomScope::Property => Some("property-scoped"),
        RandomScope::PropertyIndex => Some("property-index-scoped"),
        RandomScope::None => None,
    };
    [s.dashed.as_deref(), s.element_scoped.then_some("element-scoped"), scope]
        .into_iter().flatten().map(crate::css_escape).collect::<Vec<_>>().join(" ")
}

/// The canonical `<random-value-sharing>` words for a key named by `prop`.
fn canonical_words(s: &RandomSharing, prop: &str, index: &mut u32) -> Option<Vec<String>> {
    if s.fixed.is_some() {
        return None;
    }
    let mut ua = |indexed: bool| {
        if indexed {
            *index += 1;
            format!("ua-{prop}-{index}")
        } else {
            format!("ua-{prop}")
        }
    };
    let (element, ua) = match &s.scope {
        RandomScope::Auto => (true, Some(ua(true))),
        RandomScope::Property => (s.element_scoped, Some(ua(false))),
        RandomScope::PropertyIndex => (s.element_scoped, Some(ua(true))),
        RandomScope::Ua(u) => (s.element_scoped, Some(u.clone())),
        RandomScope::None => (s.element_scoped, None),
    };
    Some([s.dashed.clone(), element.then(|| "element-scoped".to_owned()), ua].into_iter().flatten().collect())
}

/// Rewrites every `random()` in a declaration of `prop` (outside arbitrary
/// substitution functions, whose text is kept verbatim) so its key names its
/// caching name explicitly: `random(0px, 1px)` in `width` becomes
/// `random(element-scoped ua-width-1, 0px, 1px)`. Shorthands are named before
/// they expand, so their longhands share a key.
pub(crate) fn canonicalize_random(prop: &str, tokens: &mut Vec<Token>) {
    let lower = crate::values::lowercase(prop);
    // Aliases (`-webkit-animation-delay`) cache under the property they alias.
    let prop = if prop.starts_with("--") { prop } else { crate::prop_id::canonical_property(&lower) };
    canonicalize_random_from(prop, tokens, &mut 0);
}

fn canonicalize_random_from(prop: &str, tokens: &mut Vec<Token>, index: &mut u32) {
    if !contains_random(tokens) {
        return;
    }
    let mut i = 0;
    while i < tokens.len() {
        let Token::Function(name) = &tokens[i] else {
            i += 1;
            continue;
        };
        if crate::attr::Substitution::named(name).is_some() {
            i = block_end(tokens, i) + 1;
            continue;
        }
        if !name.eq_ignore_ascii_case("random") {
            i += 1;
            continue;
        }
        let end = block_end(tokens, i).min(tokens.len());
        let args = &tokens[i + 1..end];
        let (sharing, key_len) = if leads_with_sharing(args) {
            let len = crate::values::split_var_args(args).0.len();
            match (len < args.len()).then(|| parse_sharing(&args[..len])).flatten() {
                Some(s) => (s, len + 1),
                None => {
                    i = end + 1;
                    continue;
                }
            }
        } else {
            (RandomSharing::omitted(), 0)
        };
        let Some(words) = canonical_words(&sharing, prop, index) else {
            i += 1;
            continue;
        };
        let mut new_args = Vec::with_capacity(args.len() + 2 * words.len());
        for (n, w) in words.into_iter().enumerate() {
            if n > 0 {
                new_args.push(Token::Whitespace);
            }
            new_args.push(Token::Ident(w.into()));
        }
        new_args.extend([Token::Comma, Token::Whitespace]);
        new_args.extend(args[key_len..].iter().skip_while(|t| **t == Token::Whitespace).cloned());
        tokens.splice(i + 1..end, new_args);
        i += 1;
    }
}

/// `random-item( <random-key>, [ <declaration-value>? ]# )` before unwrapping any braces.
pub(crate) fn split_item_args(args: &[Token]) -> Option<(&[Token], Vec<&[Token]>)> {
    let (key, items) = crate::values::split_var_args(args);
    if trim(key).is_empty() {
        return None;
    }
    Some((key, crate::values::split_commas(items?)))
}

/// Picks the `random-item()` index for `key` (already substituted) among `count` items.
pub(crate) fn pick_item(key: &[Token], count: usize, args: &[Token], element: Option<u64>) -> Option<usize> {
    let sharing = parse_sharing(key)?;
    let ua = PROP_SCOPE.with(|s| {
        let mut s = s.borrow_mut();
        let Property { name: prop, items: next, .. } = s.as_mut()?;
        Some(match sharing.scope {
            RandomScope::Auto | RandomScope::PropertyIndex => {
                *next += 1;
                format!("ua-item-{prop}-{next}")
            }
            _ => format!("ua-{prop}"),
        })
    }).unwrap_or_else(|| format!("ua-item-{:x}", hash_str(0, &serialize(args))));
    let u = base_value(&sharing, element, Some(&ua));
    Some(((u * count as f64).floor() as usize).min(count - 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenize;

    fn canon(prop: &str, css: &str) -> String {
        let mut t = tokenize(css);
        canonicalize_random(prop, &mut t);
        serialize(&t)
    }

    #[test]
    fn percentages_keep_the_draw_until_the_basis_is_known() {
        let value = |css: &str| crate::calc::parse_length_percentage(&tokenize(css), &Default::default()).unwrap();
        let pct = value("random(fixed 0.25, 10%, 50%)");
        assert_eq!(crate::cssom_serialize::lp_computed(&pct), "random(fixed 0.25, 10%, 50%)");
        assert_eq!(pct.resolve(200.), 40.);
        assert_eq!(pct.resolve(-200.), -20.);
        let mixed = value("random(fixed 0.5, 10px, 50%, 10px)");
        assert_eq!(mixed.resolve(120.), 40.);
        assert_eq!(mixed.resolve(10.), 10.);
        use crate::ua::tests::{read, El};
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "@property --ratio { syntax: '<percentage>'; inherits: false; initial-value: 0%; }"));
        let style = engine.compute_style(El("div"), None, &crate::parse_inline_style(
            "--ratio: random(fixed 0.25, 10%, 50%); border-image-slice: random(fixed 0.5, 10%, 50%)"), Default::default());
        assert_eq!(read(&style, "--ratio"), "20%");
        assert_eq!(read(&style, "border-image-slice"), "30%");
    }

    #[test]
    fn random_fn_seeded_step_and_fixed_evaluation() {
        // Stepped values land on min + k * step, never above max.
        assert_eq!(random_value(0.0, 100.0, Some(3.0), 0.5), 51.0, "stepped fixed 0.5");
        assert_eq!(random_value(0.0, 100.0, None, 0.5), 50.0, "unstepped fixed 0.5");
        assert_eq!(random_value(0.0, 10.0, Some(5.0), 0.999), 10.0, "last step reachable");
        assert_eq!(random_value(100.0, 10.0, None, 0.3), 100.0, "max < min picks min");
        assert_eq!(random_value(10.0, 100.0, Some(f64::INFINITY), 0.7), 10.0, "infinite step");
        assert_eq!(random_value(10.0, 100.0, Some(-5.0), 0.0), 10.0, "negative step ignored");
        assert!(random_value(10.0, f64::INFINITY, None, 0.2).is_nan(), "infinite range is NaN");
        assert!(random_value(f64::NAN, 1.0, None, 0.2).is_nan(), "NaN propagates");
        // Same key, same element: same draw; element-scoped keys differ by element.
        let el = RandomSharing { element_scoped: true, ..RandomSharing::default() };
        assert_eq!(base_value(&el, Some(7), None), base_value(&el, Some(7), None), "stable");
        assert_ne!(base_value(&el, Some(7), None), base_value(&el, Some(8), None), "element-scoped");
        let named = parse_sharing(&tokenize("--foo")).unwrap();
        assert_eq!(base_value(&named, Some(1), None), base_value(&named, Some(2), None), "shared name");
        let fixed = parse_sharing(&tokenize("fixed 0.25")).unwrap();
        assert_eq!(base_value(&fixed, None, None), 0.25, "fixed base value");
        assert!(parse_sharing(&tokenize("fixed 2")).is_none(), "fixed out of range");
        assert!(parse_sharing(&tokenize("--a --b")).is_none(), "two names");
        // Parse-time canonical caching names.
        assert_eq!(canon("width", "random(0px, 100px)"), "random(element-scoped ua-width-1, 0px, 100px)");
        assert_eq!(canon("padding", "random(0px, 1px) random(auto, 0px, 1px)"),
            "random(element-scoped ua-padding-1, 0px, 1px) random(element-scoped ua-padding-2, 0px, 1px)");
        assert_eq!(canon("width", "random(--foo property-index-scoped element-scoped , 0px, 1px)"),
            "random(--foo element-scoped ua-width-1, 0px, 1px)");
        assert_eq!(canon("font-size", "random(property-scoped, 0px, 1px)"), "random(ua-font-size, 0px, 1px)");
        assert_eq!(canon("width", "random(fixed 0.5, 0px, 1px)"), "random(fixed 0.5, 0px, 1px)");
        assert_eq!(canon("width", "random-item(auto, random(0px, 1px))"), "random-item(auto, random(0px, 1px))");
    }

    #[test]
    fn random_keys_escape_and_stay_in_colors_math_depth_and_images() {
        let get = |prop: &str, value: &str| crate::get_inline_property(&format!("{prop}: {value}"), prop);
        for (prop, value, specified) in [
            ("width", r"random(--\{ element-scoped, 0px, 100px, 3px)", r"random(--\{ element-scoped, 0px, 100px, 3px)"),
            ("color", "rgb(random(--foo, 0, 255) 0 random(--foo, 0, 255))", "rgb(random(--foo, 0, 255) 0 random(--foo, 0, 255))"),
            ("math-depth", "add(random(--foo, 0, 3))", "add(random(--foo, 0, 3))"),
            ("math-depth", "auto-add", "auto-add"),
            ("border-image-source", r#"image-set(url("example.png") 1x)"#, r#"image-set(url("example.png") 1x)"#),
            ("shape-outside", "image(red)", "image(red)"),
            ("shape-outside", "margin-box circle(50%)", "circle(50%) margin-box"),
        ] {
            assert_eq!(get(prop, value), specified, "{prop}: {value}");
        }
        for (prop, bad) in [("math-depth", "add(1px)"), ("shape-outside", "fill-box"), ("border-image-source", "red")] {
            assert_eq!(get(prop, bad), "", "{prop}: {bad} is invalid");
        }
    }
}
