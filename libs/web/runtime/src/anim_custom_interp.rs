#![forbid(unsafe_code)]
//! Sample custom property tracks in their registered computed-value space, keeping the
//! `attr()` taint (CSS Values 5 §7.7) of every value an animation or a transition shows.
use crate::anim_extra::CompositeOp;
use crate::anim_runtime::{interval, ActiveTransition, AnimationEngine, SamplePosition, Subject, TransitionEnds};
use crate::web_anim_engine::AnimTarget;
use crate::anim_interp::mix_color;
use crate::dom_adapter::DomElement;
use crate::paint_worklet_css::parse_inline_style;
use crate::tree_build::Styles;
use makepad_web_css::{eval_timing, substitute_keyframe_custom, tokenize, AnimProps,
    ComputedStyle, CustomProperties, Declaration, Multiplier, StyleEngine, Syntax, SyntaxType, TimingFunction, Token, TransitionProp,
    TransitionSpec, ViewportCtx};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_types::Color;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Sets (`Some`) or removes (`None`) `name` in `props`: in place while this holder owns the
/// layer, otherwise as a small layer over the shared map, which is never copied.
pub(crate) fn set_custom_layered(props: &mut Arc<CustomProperties>, name: &str, value: Option<Arc<Vec<Token>>>) {
    if let Some(own) = Arc::get_mut(props) {
        match value {
            Some(v) => { own.insert(name.to_owned(), v); }
            None => { own.remove(name); }
        }
        return;
    }
    *props = CustomProperties::from_parent(Arc::clone(props), vec![(Arc::from(name), value)]);
}

/// A sampled custom property: its name, its tokens and whether they are `attr()`-tainted.
pub(crate) type CustomOverride = (String, Vec<Token>, bool);

pub(crate) struct CustomStop {
    pub offset: f32,
    pub value: Vec<Token>,
    pub timing: Option<TimingFunction>,
    /// The value came from `attr()`, directly or through a tainted variable.
    pub tainted: bool,
    pub composite: Option<CompositeOp>,
}
pub(crate) struct CustomTrack {
    pub name: String,
    pub stops: Vec<CustomStop>,
    syntax: Option<Syntax>,
}

/// The custom properties whose values in `style` are `attr()`-tainted.
fn taint_of(style: &ComputedStyle) -> &[String] {
    style.inherited.ext.as_deref().map_or(&[], |e| e.custom_taint.as_slice())
}

fn custom_value(style: &ComputedStyle, name: &str) -> Option<(Vec<Token>, bool)> {
    style.custom_properties.get(name).map(|v| ((**v).clone(), taint_of(style).iter().any(|n| n == name)))
}

/// Resolves a keyframe's custom property declarations over `base`: `var()` and `attr()` are
/// substituted, a declaration waiting for another of the same keyframe resolves after it, and
/// each value records whether it is `attr()`-tainted.
pub(crate) fn apply_kf_custom_props(
    dom: &Dom,
    node: NodeId,
    base: &ComputedStyle,
    decls: &[Declaration],
) -> Option<(ComputedStyle, Vec<CustomOverride>)> {
    let mut pending: Vec<&Declaration> = decls.iter().filter(|d| !d.important && d.name.starts_with("--")).collect();
    if pending.is_empty() { return None; }
    let mut kf_base = base.clone();
    let mut tainted: Vec<String> = taint_of(base).to_vec();
    let attr = |n: &str| dom.get_attr(node, n).map(str::to_owned);
    let mut resolved = Vec::new();
    while !pending.is_empty() {
        let names: Vec<&str> = pending.iter().map(|d| d.name.as_str()).collect();
        let waits = |d: &&Declaration| d.value.iter().any(|t| matches!(t, Token::Ident(n) if *n != d.name && names.contains(&n.as_str())));
        let (mut now, mut later): (Vec<&Declaration>, Vec<&Declaration>) = pending.into_iter().partition(|d| !waits(d));
        // Declarations that only wait on each other resolve in declaration order.
        if now.is_empty() { std::mem::swap(&mut now, &mut later); }
        for d in now {
            let props = &mut kf_base.custom_properties;
            match substitute_keyframe_custom(&d.value, props, &tainted, &attr) {
                Some((val, t)) => {
                    set_custom_layered(props, &d.name, Some(Arc::new(val.clone())));
                    if t && !tainted.iter().any(|name| d.name == *name) { tainted.push(d.name.to_string()); }
                    resolved.push((d.name.to_string(), val, t));
                }
                None => set_custom_layered(props, &d.name, None),
            }
        }
        pending = later;
    }
    Some((kf_base, resolved))
}

/// The CSS-wide keyword `value` is, if it is one, in lower case.
fn wide_keyword(value: &[Token]) -> Option<String> {
    let mut words = value.iter().filter(|t| !matches!(t, Token::Whitespace));
    let (Some(Token::Ident(word)), None) = (words.next(), words.next()) else { return None };
    let word = word.to_ascii_lowercase();
    matches!(word.as_str(), "inherit" | "initial" | "unset" | "revert" | "revert-layer" | "revert-rule").then_some(word)
}

/// A keyframe's declarations with `inherit`, `initial` and `unset` of registered custom
/// properties replaced by the value they stand for, so that it interpolates; `None` when there
/// are none. An `attr()`-tainted value stays a keyword, which the cascade resolves with its taint.
pub(crate) fn resolve_keyframe_keywords(engine: &StyleEngine, parent: Option<&ComputedStyle>, decls: &[Declaration]) -> Option<Vec<Declaration>> {
    let resolved = |d: &Declaration| {
        if !d.name.starts_with("--") { return None; }
        let word = wide_keyword(&d.value)?;
        let rule = engine.registry().get(&d.name)?;
        let inherits = match word.as_str() { "inherit" => true, "initial" => false, "unset" => rule.inherits, _ => return None };
        match parent.filter(|_| inherits).and_then(|p| custom_value(p, &d.name)) {
            Some((value, tainted)) => (!tainted).then_some(value),
            None => rule.initial.as_deref().cloned(),
        }
    };
    if !decls.iter().any(|d| resolved(d).is_some()) { return None; }
    Some(decls.iter().map(|d| match resolved(d) {
        Some(value) => Declaration { raw: None, value, ..d.clone() },
        None => d.clone(),
    }).collect())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn push_custom_stops(
    custom_tracks: &mut Vec<CustomTrack>,
    offset: f32,
    resolved: Vec<CustomOverride>,
    timing: Option<TimingFunction>,
    composite: Option<CompositeOp>,
    computed: &ComputedStyle,
    engine: &StyleEngine,
) {
    for (name, value, tainted) in resolved {
        let rule = engine.registry().get(&name);
        let value = if let Some(rule) = rule {
            // A registered `<url>` never takes an `attr()`-derived value.
            let url = matches!(&rule.syntax, Syntax::Typed(alts) if alts.iter().any(|(t, _)| *t == SyntaxType::Url));
            if tainted && url { continue; }
            if makepad_web_css::matches_syntax(&rule.syntax, &value) {
                let Some(tokens) = computed.custom_properties.get(&name) else { continue };
                tokens.as_ref().clone()
            } else if wide_keyword(&value).is_some_and(|w| w.starts_with("revert")) {
                // The value under the animation, as a missing keyframe would show.
                continue;
            } else {
                // Invalid at computed-value time: it combines with nothing and the cascade,
                // which gets it as it is, shows the inherited or initial value.
                value
            }
        } else {
            value
        };
        let idx = custom_tracks.iter().position(|t| t.name == name).unwrap_or_else(|| {
            custom_tracks.push(CustomTrack { name, stops: vec![], syntax: rule.map(|r| r.syntax.clone()) });
            custom_tracks.len() - 1
        });
        custom_tracks[idx].stops.push(CustomStop { offset, value, timing, tainted, composite });
    }
}

/// How two values of one registered type combine (CSS Properties and Values 1 §6.1):
/// interpolation weighs them `1 - p` and `p`; addition and accumulation sum them, the first
/// `n` times when an iteration accumulates the final keyframe value.
#[derive(Clone, Copy)]
enum Combine {
    Mix(f32),
    Add,
    Accumulate(f64),
}

impl Combine {
    fn weigh(self) -> impl Fn(f64, f64) -> f64 {
        move |u, v| match self {
            Combine::Mix(p) if p == 0. => u,
            Combine::Mix(p) if p == 1. => v,
            Combine::Mix(p) => u * (1. - f64::from(p)) + v * f64::from(p),
            Combine::Add => u + v,
            Combine::Accumulate(n) => u * n + v,
        }
    }
}

/// The registered type of a computed value: the first alternative of `syntax` it matches.
fn value_type<'a>(syntax: &'a Syntax, v: &[Token]) -> Option<&'a (SyntaxType, Multiplier)> {
    let Syntax::Typed(alternatives) = syntax else { return None };
    alternatives.iter().find(|(ty, m)| makepad_web_css::matches_syntax(&Syntax::Typed(vec![(ty.clone(), *m)]), v))
}

/// The items of a `+` (space) or `#` (comma) list; one item for a single value.
fn list_items(text: &str, multiplier: Multiplier) -> Vec<&str> {
    if multiplier == Multiplier::One { return vec![text.trim()]; }
    let mut out = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 && multiplier == Multiplier::Comma => { out.push(&text[start..i]); start = i + 1; }
            ' ' if depth == 0 && multiplier == Multiplier::Space => { out.push(&text[start..i]); start = i + 1; }
            _ => {}
        }
    }
    out.push(&text[start..]);
    out.into_iter().map(str::trim).filter(|s| !s.is_empty()).collect()
}

/// A legacy color mixes in premultiplied sRGB; a modern one keeps its Oklab coordinates
/// through `color-mix()`. Sums keep their channels unclamped until the value computes.
fn combine_color(a: &[Token], b: &[Token], how: Combine, current: Color) -> Option<String> {
    use makepad_web_css::tokenizer::serialize;
    let (x, y) = (makepad_web_css::parse_color(a, current)?, makepad_web_css::parse_color(b, current)?);
    let p = match how {
        Combine::Mix(p) => p,
        _ => {
            let w = how.weigh();
            let alpha = |c: Color| f64::from(c.a) / 255.;
            let sum = w(alpha(x), alpha(y)).min(1.);
            if sum <= 0. { return Some("transparent".into()); }
            let ch = |u: u8, v: u8| w(f64::from(u) * alpha(x), f64::from(v) * alpha(y)) / sum;
            return Some(format!("rgba({}, {}, {}, {sum})", ch(x.r, y.r), ch(x.g, y.g), ch(x.b, y.b)));
        }
    };
    let modern = |tokens: &[Token]| matches!(tokens.first(), Some(Token::Function(f))
        if matches!(f.as_str(), "color" | "lab" | "lch" | "oklab" | "oklch"));
    if (modern(a) || modern(b)) && (0.0..=1.0).contains(&p) {
        return Some(format!("color-mix(in oklab, {}, {} {}%)", serialize(a), serialize(b), 100. * p));
    }
    let c = mix_color(x, y, p);
    Some(format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, f32::from(c.a) / 255.))
}

/// Combines one item of a registered value; a calculation the item parser does not pair
/// combines as `calc()`.
fn combine_item(ty: &SyntaxType, x: &str, y: &str, how: Combine, current: Color) -> Option<String> {
    use SyntaxType as T;
    match ty {
        T::Color => combine_color(&tokenize(x), &tokenize(y), how, current),
        T::TransformFunction => match how {
            Combine::Mix(p) => crate::anim_extra::mix_transforms(x, y, p, &how.weigh()),
            _ => crate::anim_extra::combine_values(x, y, false, &how.weigh()),
        },
        T::Number | T::Integer | T::Length | T::Percentage | T::LengthPercentage | T::Angle | T::Time | T::Resolution => {
            crate::anim_extra::combine_values(x, y, *ty == T::Integer, &how.weigh()).or_else(|| {
                let (wa, wb) = match how { Combine::Mix(p) => (1. - f64::from(p), f64::from(p)), Combine::Add => (1., 1.), Combine::Accumulate(n) => (n, 1.) };
                Some(format!("calc(({x}) * {wa} + ({y}) * {wb})"))
            })
        }
        _ => None,
    }
}

/// Combines two computed values of a registered custom property; `None` when they do not
/// combine (different types or list lengths, or a discrete type) and so flip or replace.
/// Endpoints have already gone through the cascade with the target's font and viewport;
/// the result computes again when the animated value cascades.
fn combine_registered(syntax: &Syntax, a: &[Token], b: &[Token], how: Combine, current: Color) -> Option<Vec<Token>> {
    use makepad_web_css::tokenizer::serialize;
    let ty = value_type(syntax, a)?;
    if value_type(syntax, b) != Some(ty) { return None; }
    let (kind, multiplier) = ty;
    if *kind == SyntaxType::Color && *multiplier == Multiplier::One {
        return combine_color(a, b, how, current).map(|c| tokenize(&c));
    }
    let (x, y) = (serialize(a), serialize(b));
    let text = match (kind, how) {
        // Lists add by concatenation.
        (SyntaxType::TransformList, Combine::Add) => format!("{x} {y}"),
        (SyntaxType::TransformList, Combine::Mix(p)) => crate::anim_extra::mix_transforms(&x, &y, p, &how.weigh())?,
        (SyntaxType::TransformList, Combine::Accumulate(_)) => crate::anim_extra::combine_values(&x, &y, false, &how.weigh())?,
        _ => {
            let (xs, ys) = (list_items(&x, *multiplier), list_items(&y, *multiplier));
            if xs.len() != ys.len() { return None; }
            let parts = xs.iter().zip(&ys).map(|(x, y)| combine_item(kind, x, y, how, current)).collect::<Option<Vec<_>>>()?;
            parts.join(if *multiplier == Multiplier::Comma { ", " } else { " " })
        }
    };
    Some(tokenize(&text))
}

fn interpolate_registered_custom(syntax: &Syntax, left: &[Token], right: &[Token], p: f32, current: Color) -> Option<Vec<Token>> {
    combine_registered(syntax, left, right, Combine::Mix(p), current)
}

/// Samples each track into `out`. A neutral endpoint shows the underlying value with its taint;
/// an additive one adds to it, tainted when either side is; an interpolated value is tainted
/// when either endpoint is, a discrete one when the endpoint it shows is. With an accumulating
/// `iteration_composite`, each completed iteration adds the final keyframe value once more
/// (Web Animations 2 §5.3.4).
pub(crate) fn sample_custom_tracks(
    easing: TimingFunction, custom_tracks: &[CustomTrack], position: SamplePosition,
    effect: CompositeOp, iteration_composite: CompositeOp, out: &mut ComputedStyle,
) -> Vec<CustomOverride> {
    let SamplePosition { value, before_flag, iteration, .. } = position;
    let current = out.inherited.color;
    let mut changed = Vec::new();
    for track in custom_tracks {
        let (left, right) = interval(&track.stops, |s| s.offset, value);
        let low = left.map_or(0., |s| s.offset);
        let high = right.map_or(1., |s| s.offset);
        let timing = left.and_then(|s| s.timing).unwrap_or(easing);
        let progress = if high == low {
            0.
        } else {
            eval_timing(timing, (value - low) / (high - low), before_flag)
        };
        let underlying = custom_value(out, &track.name);
        let effective = |stop: Option<&CustomStop>| -> Option<(Vec<Token>, bool)> {
            let Some(stop) = stop else { return underlying.clone() };
            let how = match stop.composite.unwrap_or(effect) {
                CompositeOp::Replace => None,
                CompositeOp::Add => Some(Combine::Add),
                CompositeOp::Accumulate => Some(Combine::Accumulate(1.)),
            };
            if let (Some(how), Some(syntax), Some((u, ut))) = (how, &track.syntax, &underlying) {
                if let Some(sum) = combine_registered(syntax, u, &stop.value, how, current) {
                    return Some((sum, *ut || stop.tainted));
                }
            }
            Some((stop.value.clone(), stop.tainted))
        };
        let (a, b) = (effective(left), effective(right));
        let interpolated = match (&track.syntax, &a, &b) {
            (Some(syntax), Some((a, at)), Some((b, bt))) if progress != 0. && progress != 1. =>
                interpolate_registered_custom(syntax, a, b, progress, current).map(|v| (v, *at || *bt)),
            _ => None,
        };
        let mut shown = interpolated.or(if progress < 0.5 { a } else { b });
        // The final keyframe is the last one at offset 1, else the neutral one.
        let last = track.stops.last().filter(|s| s.offset == 1.).map(|s| (&s.value, s.tainted));
        if let (Some((v, t)), Some(syntax), Some((last, last_tainted))) = (&mut shown, &track.syntax, last.or(underlying.as_ref().map(|(v, t)| (v, *t)))) {
            if iteration_composite == CompositeOp::Accumulate && iteration > 0. {
                if let Some(sum) = combine_registered(syntax, last, v, Combine::Accumulate(iteration), current) {
                    (*v, *t) = (sum, *t || last_tainted);
                }
            }
        }
        if let Some((value, tainted)) = shown {
            set_custom_layered(&mut out.custom_properties, &track.name, Some(Arc::new(value.clone())));
            changed.push((track.name.clone(), value, tainted));
        }
    }
    changed
}

/// Recomputes the animated nodes with their custom property overrides, then their subtrees.
/// Overrides carrying `attr()`-derived values stay `attr()`-tainted, and the names a CSS or
/// Web animation (not a transition) supplies on a node in `animated` become animation-tainted
/// (CSS Variables 1 §3.1), which descendants inherit through `var()` and `ident()`.
pub(crate) fn recompute_animated_custom_vars_tainted(
    dom: &Dom,
    out: &mut Styles,
    engine: &StyleEngine,
    vp: ViewportCtx,
    mut changed: HashMap<NodeId, Vec<CustomOverride>>,
    animated: &HashMap<NodeId, Vec<String>>,
    animated_nodes: &mut HashSet<NodeId>,
) {
    let mut stack: Vec<_> = changed.keys().copied().filter(|&node| {
        !dom.ancestors(node).any(|p| changed.contains_key(&p))
    }).collect();
    while let Some(node) = stack.pop() {
        let mut inline = dom.get_attr(node, "style").map(parse_inline_style).unwrap_or_default();
        let mut tainted = Vec::new();
        for (name, value, t) in changed.remove(&node).unwrap_or_default() {
            if t { tainted.push(name.clone()); }
            inline.push(Declaration { name: name.into(), value, raw: None, important: false });
        }
        let parent = dom.parent(node).and_then(|p| out.elements.get(&p));
        let mut fresh = engine.compute_style_with_custom_taint(DomElement::new(dom, node), parent, &inline, vp, &tainted);
        if let Some(names) = animated.get(&node) {
            let mut e = fresh.inherited.ext.as_deref().cloned().unwrap_or_default();
            for n in names {
                if !e.anim_taint.contains(n) { e.anim_taint.push(n.clone()); }
            }
            Arc::make_mut(&mut fresh.inherited).ext = Some(Arc::new(e));
        }
        out.elements.insert(node, fresh);
        animated_nodes.insert(node);
        stack.extend(dom.children(node).filter(|&c| dom.element_data(c).is_some()));
    }
}

/// The endpoints of a custom property transition (CSS Transitions 2 §3). `None` is the
/// guaranteed-invalid value; each endpoint keeps its `attr()` taint.
pub(crate) struct CustomEnds {
    pub(crate) name: String,
    from: Option<(Vec<Token>, bool)>,
    to: Option<(Vec<Token>, bool)>,
    syntax: Option<Syntax>,
}

/// Whether `anim` can transition custom properties: `transition-property` names one, or is `all`
/// with some registered.
pub(crate) fn transitions_custom(anim: &AnimProps, engine: &StyleEngine) -> bool {
    !anim.resolved_custom_transitions().is_empty()
        || !engine.registry().is_empty() && anim.resolved_transitions().iter().any(|s| matches!(s.property, TransitionProp::All))
}

/// Whether an idle target has a different endpoint for a custom property
/// covered by this transition list. `all` includes only registered names.
pub(crate) fn custom_transition_changed(
    node: NodeId, anim: &AnimProps, prior: &ComputedStyle, base: &ComputedStyle, engine: &StyleEngine,
) -> bool {
    custom_transition_specs(anim, prior, base, &[], node, engine).into_iter()
        .any(|(name, ..)| custom_value(prior, &name) != custom_value(base, &name))
}

/// The custom properties `anim` transitions, each with its spec and whether discrete steps
/// are allowed: those `transition-property` names, and under `all` every registered one that
/// changes or is transitioning on `node` (CSS Transitions 2 §3).
fn custom_transition_specs(
    anim: &AnimProps, prior: &ComputedStyle, base: &ComputedStyle, running: &[ActiveTransition], node: NodeId, engine: &StyleEngine,
) -> Vec<(String, TransitionSpec, bool)> {
    let mut list = anim.resolved_custom_transitions();
    let specs = anim.resolved_transitions();
    let Some((i, all)) = specs.iter().enumerate().rev().find(|(_, s)| matches!(s.property, TransitionProp::All)) else { return list };
    let (before, after) = (&prior.custom_properties, &base.custom_properties);
    // A transition on `all` compares the registered names. Walking the two
    // inherited maps would also scan every unrelated variable twice.
    let scan = !Arc::ptr_eq(before, after);
    let mut names: Vec<String> = engine.registry().names().take_while(|_| scan)
        .filter(|&n| before.get(n) != after.get(n)).map(str::to_owned)
        .chain(running.iter().filter(|t| t.node == node).filter_map(|t| match &t.subject {
            Subject::Custom(ends) => Some(ends.name.clone()),
            Subject::Css(_) => None,
        }))
        .collect();
    names.sort_unstable();
    names.dedup();
    let discrete = crate::anim_runtime::allows_discrete(anim, i);
    for name in names {
        if !list.iter().any(|(n, ..)| *n == name) {
            list.push((name, all.clone(), discrete));
        }
    }
    list
}

impl AnimationEngine {
    /// True when a CSS or script animation on `node` animates the custom property `name`.
    fn animates_custom(&self, node: NodeId, name: &str) -> bool {
        let named = |tracks: &[CustomTrack]| tracks.iter().any(|t| t.name == name);
        self.animations.iter().any(|a| a.shown_on() == Some(node) && a.target == AnimTarget::Element && !a.canceled && named(&a.custom_tracks))
            || self.js_animations.iter().any(|a| a.node == node && !a.canceled && named(&a.custom_tracks))
    }

    /// Starts the custom property transitions a style change on `node` triggers and keeps the
    /// running ones still heading for the same value. A change that cannot interpolate starts
    /// only with `transition-behavior: allow-discrete`. The before-change value is the shown
    /// one while an effect animates the property, else the previous base value: the shown style
    /// may have been recascaded with the element's new declarations.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reconcile_custom_transitions(
        &mut self, prev: &mut Vec<ActiveTransition>, node: NodeId, anim: &AnimProps,
        prior: &ComputedStyle, shown: &ComputedStyle, base: &ComputedStyle, engine: &StyleEngine, now: f64,
    ) {
        for (name, spec, discrete) in custom_transition_specs(anim, prior, base, prev, node, engine) {
            let to = custom_value(base, &name);
            let syntax = engine.registry().get(&name).map(|r| r.syntax.clone());
            let value = |v: &Option<(Vec<Token>, bool)>| v.as_ref().map(|v| v.0.clone());
            let same = |t: &ActiveTransition| matches!(&t.subject, Subject::Custom(e) if e.name == name);
            let mut running = false;
            if let Some(i) = prev.iter().position(|t| t.node == node && same(t)) {
                let mut transition = prev.swap_remove(i);
                // A registration change ends it, as the value now computes and interpolates differently,
                // and so does an `attr()` taint the value gains or loses.
                if matches!(&transition.subject, Subject::Custom(e) if e.to == to && e.syntax == syntax) {
                    self.transitions.push(transition);
                    continue;
                }
                transition.cancel(&mut self.pending_events, now);
                self.retire_canceled(&transition);
                running = true;
            }
            let duration = spec.duration_ms.max(0.);
            if duration + spec.delay_ms <= 0. { continue; }
            let before = if running || self.animates_custom(node, &name) { shown } else { prior };
            let from = custom_value(before, &name);
            if !running && value(&custom_value(prior, &name)) == value(&to) || value(&from) == value(&to) { continue; }
            let smooth = matches!((&syntax, &from, &to),
                (Some(s), Some(a), Some(b)) if interpolate_registered_custom(s, &a.0, &b.0, 0.5, base.inherited.color).is_some());
            if !smooth && !discrete { continue; }
            let ends = TransitionEnds {
                from: shown.clone(), to: base.clone(), reversing_start: shown.clone(),
                factor: 1., duration, delay: spec.delay_ms, timing: spec.timing,
            };
            let subject = Subject::Custom(Arc::new(CustomEnds { name, from, to, syntax }));
            let t = self.start_transition(node, AnimTarget::Element, subject, ends, now);
            self.transitions.push(t);
        }
    }
}

/// Samples the running custom property transitions into `changed`; a finished one shows
/// its underlying value.
pub(crate) fn sample_custom_transitions(
    list: &[ActiveTransition], now: f64, out: &Styles, changed: &mut HashMap<NodeId, Vec<CustomOverride>>,
) {
    for t in list {
        let Subject::Custom(ends) = &t.subject else { continue };
        let elapsed = t.current_time(now) - t.delay;
        if t.canceled || elapsed >= t.duration { continue; }
        let Some(node) = t.shown_on() else { continue };
        let p = eval_timing(t.timing, t.progress(now), elapsed < 0.);
        let current = out.elements.get(&node).map_or(Color::BLACK, |s| s.inherited.color);
        let smooth = match (&ends.syntax, &ends.from, &ends.to) {
            (Some(s), Some(a), Some(b)) => interpolate_registered_custom(s, &a.0, &b.0, p, current).map(|v| (v, a.1 || b.1)),
            _ => None,
        };
        let shown = smooth.or_else(|| if p < 0.5 { ends.from.clone() } else { ends.to.clone() });
        // The guaranteed-invalid value is what `initial` gives an unregistered property.
        let (tokens, tainted) = shown.unwrap_or_else(|| (vec![Token::Ident("initial".into())], false));
        changed.entry(node).or_default().push((ends.name.clone(), tokens, tainted));
    }
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeEvent};
    use makepad_web_net::MockTransport;
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

    #[test]
    fn attr_taint_preserved_through_discrete_animation() {
        let html = r#"<!doctype html><style>
            @property --s { syntax: "<string>"; inherits: false; initial-value: "x"; }
            @keyframes leak { from { --s: "x"; } to { --s: attr(href); } }
            @keyframes safe { from { --s: "x"; } to { --s: "https://x.test/b.png"; } }
            #a { --s: attr(href); animation: leak 100s linear; background-image: image-set(var(--s)); }
            #c { animation: safe 100s linear; background-image: image-set(var(--s)); }
            #t { --u: attr(data-x); transition: --u 100s allow-discrete; background-image: image-set(var(--u)); }
            #t.go { --u: "https://x.test/safe.png"; }
        </style><div id="a" href="https://x.test/secret.png"></div><div id="c"></div>
        <div id="t" data-x="https://x.test/secret.png"></div>"#;
        let source = r#"const bg = id => getComputedStyle(document.getElementById(id)).backgroundImage;
            const seek = (id, t) => document.getElementById(id).getAnimations().forEach(a => a.currentTime = t);
            seek('a', 60000); seek('c', 60000);
            const mid = bg('a'), control = bg('c');
            seek('a', 300000);
            const after = bg('a');
            const before = bg('t');
            document.getElementById('t').classList.add('go');
            [mid, after, control, before, bg('t')].join('|')"#;
        let mut page = PageSession::with_transport(Size::new(300., 200.), Default::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        let out = events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            _ => None,
        }).expect("evaluates");
        let parts: Vec<&str> = out.split('|').collect();
        assert_eq!(parts[0], "none", "a discrete keyframe from attr() stays tainted mid-animation: {out}");
        assert_eq!(parts[1], "none", "the tainted base shows after the animation: {out}");
        assert!(parts[2].contains("b.png"), "an untainted keyframe string still becomes a URL: {out}");
        assert_eq!(parts[3], "none", "the attr() string is tainted before the transition: {out}");
        assert_eq!(parts[4], "none", "a discrete transition from a tainted value keeps the taint: {out}");
    }
}

/// Cascade 5 §7.3.3: `revert` in a keyframe rolls the property back to the user-agent
/// origin, the only origin below author animations here; the declaration takes the value
/// the UA cascade gives `node` (`margin-top: revert` on an `<h1>` is its `0.67em`). `all:
/// revert` gives every longhand of `all` its UA value, after the `all` declaration, which
/// keeps reverting a longhand with no serialized value. Cost: one UA-only cascade of `node`,
/// only for a keyframe that names `revert`.
pub(crate) fn resolve_keyframe_revert(dom: &Dom, node: NodeId, engine: &StyleEngine, parent: Option<&ComputedStyle>,
    vp: ViewportCtx, decls: &mut Vec<Declaration>) {
    let reverts = |d: &Declaration| !d.name.starts_with("--")
        && matches!(d.value.iter().filter(|t| !matches!(t, Token::Whitespace)).collect::<Vec<_>>().as_slice(),
            [Token::Ident(v)] if v.eq_ignore_ascii_case("revert"));
    if !decls.iter().any(reverts) {
        return;
    }
    let ua = engine.compute_ua_property_style(DomElement::new(dom, node), parent, vp);
    let ua_value = |name: &str| makepad_web_css::serialize_computed_property(&ua, None, None, makepad_web_types::Size::default(), name);
    for d in std::mem::take(decls) {
        if !reverts(&d) {
            decls.push(d);
        } else if d.name.eq_ignore_ascii_case("all") {
            let important = d.important;
            decls.push(d);
            for name in makepad_web_css::cssom::listed_longhands("all").unwrap() {
                let value = ua_value(name);
                if !value.is_empty() {
                    decls.push(Declaration { raw: None, value: tokenize(&value), name: name.into(), important });
                }
            }
        } else {
            let value = ua_value(&d.name);
            decls.push(Declaration { raw: None, value: tokenize(&value), ..d });
        }
    }
}
