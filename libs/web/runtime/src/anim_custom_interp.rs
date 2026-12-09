#![forbid(unsafe_code)]
//! Sample custom property tracks in their registered computed-value space, keeping the
//! `attr()` taint (CSS Values 5 §7.7) of every value an animation or a transition shows.
use crate::anim_extra::CompositeOp;
use crate::anim_interp::{lerp, mix_color};
use crate::dom_adapter::DomElement;
use crate::tree_build::Styles;
use makepad_web_css::{eval_timing, parse_inline_style, substitute_keyframe_custom, tokenize, AnimProps, AnimationSpec,
    ComputedStyle, Declaration, Multiplier, StyleEngine, Syntax, SyntaxType, TimingFunction, Token, ViewportCtx};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_types::Color;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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
            let props = Arc::make_mut(&mut kf_base.custom_properties);
            match substitute_keyframe_custom(&d.value, props, &tainted, &attr) {
                Some((val, t)) => {
                    props.insert(d.name.clone(), Arc::new(val.clone()));
                    if t && !tainted.contains(&d.name) { tainted.push(d.name.clone()); }
                    resolved.push((d.name.clone(), val, t));
                }
                None => { props.remove(&d.name); }
            }
        }
        pending = later;
    }
    Some((kf_base, resolved))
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
            if !makepad_web_css::matches_syntax(&rule.syntax, &value) { continue; }
            // A registered `<url>` never takes an `attr()`-derived value.
            let url = matches!(&rule.syntax, Syntax::Typed(alts) if alts.iter().any(|(t, _)| *t == SyntaxType::Url));
            if tainted && url { continue; }
            let Some(tokens) = computed.custom_properties.get(&name) else { continue };
            tokens.as_ref().clone()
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

/// Endpoints have already gone through the cascade with the target's font and
/// viewport. Keep percentages symbolic until the consuming property has a basis.
fn interpolate_registered_custom(
    syntax: &Syntax, left: &[Token], right: &[Token], p: f32, current: Color,
) -> Option<Vec<Token>> {
    let Syntax::Typed(types) = syntax else { return None };
    for (ty, multiplier) in types {
        if *multiplier != Multiplier::One { continue; }
        let value = match (ty, left, right) {
            (SyntaxType::Number, [Token::Number { value: x, .. }], [Token::Number { value: y, .. }]) => {
                let value = lerp(*x, *y, p);
                vec![Token::Number { value, is_integer: value.fract() == 0., has_sign: value < 0. }]
            }
            (SyntaxType::Percentage | SyntaxType::LengthPercentage, [Token::Percentage(x)], [Token::Percentage(y)]) =>
                vec![Token::Percentage(lerp(*x, *y, p))],
            (SyntaxType::Length | SyntaxType::LengthPercentage | SyntaxType::Angle,
                [Token::Dimension { value: x, unit, .. }], [Token::Dimension { value: y, unit: other, .. }])
                if unit == other && ((unit == "deg" && *ty == SyntaxType::Angle)
                    || (unit == "px" && *ty != SyntaxType::Angle)) => {
                let value = lerp(*x, *y, p);
                vec![Token::Dimension { value, unit: unit.clone(), is_integer: value.fract() == 0., has_sign: value < 0. }]
            }
            (SyntaxType::Color, _, _) => {
                let (Some(a), Some(b)) = (makepad_web_css::parse_color(left, current),
                    makepad_web_css::parse_color(right, current)) else { continue };
                // Legacy colors interpolate in premultiplied sRGB. For modern
                // colors let the CSS color engine retain the Oklab coordinates.
                let modern = |tokens: &[Token]| matches!(tokens.first(), Some(Token::Function(f))
                    if matches!(f.as_str(), "color" | "lab" | "lch" | "oklab" | "oklch"));
                if (modern(left) || modern(right)) && (0.0..=1.0).contains(&p) {
                    use makepad_web_css::tokenizer::serialize;
                    return Some(tokenize(&format!("color-mix(in oklab, {}, {} {}%)",
                        serialize(left), serialize(right), 100. * p)));
                }
                let c = mix_color(a, b, p);
                tokenize(&format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, f32::from(c.a) / 255.))
            }
            (SyntaxType::LengthPercentage, _, _) => {
                let component = Syntax::Typed(vec![(SyntaxType::LengthPercentage, Multiplier::One)]);
                if !makepad_web_css::matches_syntax(&component, left)
                    || !makepad_web_css::matches_syntax(&component, right) { continue; }
                use makepad_web_css::tokenizer::serialize;
                tokenize(&format!("calc(({}) * {} + ({}) * {})", serialize(left), 1. - p, serialize(right), p))
            }
            _ => continue,
        };
        return Some(value);
    }
    None
}

/// `a + b` for an additive keyframe on a registered `<number>`, `<length>`,
/// `<length-percentage>` or `<number>+` (CSS Properties and Values 1 §6).
fn add_registered_custom(syntax: &Syntax, a: &[Token], b: &[Token]) -> Option<Vec<Token>> {
    let Syntax::Typed(types) = syntax else { return None };
    let num = |v: f32| Token::Number { value: v, is_integer: v.fract() == 0., has_sign: v < 0. };
    let numbers = |t: &[Token]| -> Option<Vec<f32>> {
        t.iter().filter(|t| !matches!(t, Token::Whitespace))
            .map(|t| match t { Token::Number { value, .. } => Some(*value), _ => None }).collect()
    };
    for (ty, multiplier) in types {
        let value = match (ty, multiplier, a, b) {
            (SyntaxType::Number, Multiplier::One, [Token::Number { value: x, .. }], [Token::Number { value: y, .. }]) => vec![num(x + y)],
            (SyntaxType::Number, Multiplier::Space, _, _) => {
                let (Some(xs), Some(ys)) = (numbers(a), numbers(b)) else { continue };
                if xs.len() != ys.len() || xs.is_empty() { continue; }
                let mut out = Vec::new();
                for (i, (x, y)) in xs.iter().zip(&ys).enumerate() {
                    if i > 0 { out.push(Token::Whitespace); }
                    out.push(num(x + y));
                }
                out
            }
            (SyntaxType::Length | SyntaxType::LengthPercentage, Multiplier::One,
                [Token::Dimension { value: x, unit, .. }], [Token::Dimension { value: y, unit: other, .. }]) if unit == other => {
                let value = x + y;
                vec![Token::Dimension { value, unit: unit.clone(), is_integer: value.fract() == 0., has_sign: value < 0. }]
            }
            (SyntaxType::LengthPercentage, Multiplier::One, [Token::Percentage(x)], [Token::Percentage(y)]) => vec![Token::Percentage(x + y)],
            (SyntaxType::LengthPercentage, Multiplier::One, _, _) => {
                use makepad_web_css::tokenizer::serialize;
                tokenize(&format!("calc(({}) + ({}))", serialize(a), serialize(b)))
            }
            _ => continue,
        };
        return Some(value);
    }
    None
}

/// Samples each track into `out`. A neutral endpoint shows the underlying value with its taint;
/// an additive one adds to it, tainted when either side is; an interpolated value is tainted
/// when either endpoint is, a discrete one when the endpoint it shows is.
pub(crate) fn sample_custom_tracks(
    spec: &AnimationSpec, custom_tracks: &[CustomTrack], value: f32,
    before_flag: bool, effect: CompositeOp, out: &mut ComputedStyle,
) -> Vec<CustomOverride> {
    let mut changed = Vec::new();
    for track in custom_tracks {
        let idx = track.stops.partition_point(|stop| stop.offset <= value);
        let left = idx.checked_sub(1).map(|i| &track.stops[i]);
        let right = track.stops.get(idx);
        let low = left.map_or(0., |s| s.offset);
        let high = right.map_or(1., |s| s.offset);
        let timing = left.and_then(|s| s.timing).unwrap_or(spec.timing);
        let progress = if high == low {
            0.
        } else {
            eval_timing(timing, (value - low) / (high - low), before_flag)
        };
        let underlying = custom_value(out, &track.name);
        let effective = |stop: Option<&CustomStop>| -> Option<(Vec<Token>, bool)> {
            let Some(stop) = stop else { return underlying.clone() };
            if stop.composite.unwrap_or(effect) != CompositeOp::Replace {
                if let (Some(syntax), Some((u, ut))) = (&track.syntax, &underlying) {
                    if let Some(sum) = add_registered_custom(syntax, u, &stop.value) {
                        return Some((sum, *ut || stop.tainted));
                    }
                }
            }
            Some((stop.value.clone(), stop.tainted))
        };
        let (a, b) = (effective(left), effective(right));
        let interpolated = match (&track.syntax, &a, &b) {
            (Some(syntax), Some((a, at)), Some((b, bt))) if progress != 0. && progress != 1. =>
                interpolate_registered_custom(syntax, a, b, progress, out.inherited.color).map(|v| (v, *at || *bt)),
            _ => None,
        };
        if let Some((value, tainted)) = interpolated.or(if progress < 0.5 { a } else { b }) {
            Arc::make_mut(&mut out.custom_properties).insert(track.name.clone(), Arc::new(value.clone()));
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
            inline.push(Declaration { name, value, raw: None, important: false });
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

/// A running transition of a custom property (CSS Transitions 2 §3). `None` is the
/// guaranteed-invalid value; each endpoint keeps its `attr()` taint.
pub(crate) struct ActiveCustomTransition {
    pub(crate) node: NodeId,
    name: String,
    from: Option<(Vec<Token>, bool)>,
    to: Option<(Vec<Token>, bool)>,
    syntax: Option<Syntax>,
    start: f64,
    duration: f64,
    delay: f64,
    timing: TimingFunction,
}

/// Starts the custom property transitions a style change on `node` triggers and keeps the
/// running ones still heading for the same value. A change that cannot interpolate starts
/// only with `transition-behavior: allow-discrete`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_custom_transitions(
    active: &mut Vec<ActiveCustomTransition>, prev: &mut Vec<ActiveCustomTransition>, node: NodeId, anim: &AnimProps,
    prior: &ComputedStyle, shown: &ComputedStyle, base: &ComputedStyle, engine: &StyleEngine, now: f64,
) {
    for (name, spec, discrete) in anim.resolved_custom_transitions() {
        let to = custom_value(base, &name);
        if let Some(i) = prev.iter().position(|t| t.node == node && t.name == name) {
            let running = prev.swap_remove(i);
            if running.to.as_ref().map(|v| &v.0) == to.as_ref().map(|v| &v.0) {
                active.push(running);
                continue;
            }
        }
        if spec.duration_ms.max(0.) + spec.delay_ms <= 0. { continue; }
        let value = |v: &Option<(Vec<Token>, bool)>| v.as_ref().map(|v| v.0.clone());
        let from = custom_value(shown, &name);
        if value(&custom_value(prior, &name)) == value(&to) || value(&from) == value(&to) { continue; }
        let syntax = engine.registry().get(&name).map(|r| r.syntax.clone());
        let smooth = matches!((&syntax, &from, &to),
            (Some(s), Some(a), Some(b)) if interpolate_registered_custom(s, &a.0, &b.0, 0.5, base.inherited.color).is_some());
        if !smooth && !discrete { continue; }
        active.push(ActiveCustomTransition {
            node, name, from, to, syntax, start: now, duration: spec.duration_ms.max(0.), delay: spec.delay_ms, timing: spec.timing,
        });
    }
}

/// Samples the running custom property transitions into `changed`, dropping finished ones.
pub(crate) fn sample_custom_transitions(
    list: &mut Vec<ActiveCustomTransition>, now: f64, out: &Styles, changed: &mut HashMap<NodeId, Vec<CustomOverride>>,
) {
    list.retain(|t| {
        let elapsed = now - t.start - t.delay;
        if elapsed >= t.duration { return false; }
        let raw = if elapsed <= 0. { 0. } else { (elapsed / t.duration) as f32 };
        let p = eval_timing(t.timing, raw, elapsed < 0.);
        let current = out.elements.get(&t.node).map_or(Color::BLACK, |s| s.inherited.color);
        let smooth = match (&t.syntax, &t.from, &t.to) {
            (Some(s), Some(a), Some(b)) => interpolate_registered_custom(s, &a.0, &b.0, p, current).map(|v| (v, a.1 || b.1)),
            _ => None,
        };
        let shown = smooth.or_else(|| if p < 0.5 { t.from.clone() } else { t.to.clone() });
        // The guaranteed-invalid value is what `initial` gives an unregistered property.
        let (tokens, tainted) = shown.unwrap_or_else(|| (vec![Token::Ident("initial".into())], false));
        changed.entry(t.node).or_default().push((t.name.clone(), tokens, tainted));
        true
    });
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
            #a { --s: attr(href); animation: leak 1s linear; background-image: image-set(var(--s)); }
            #c { animation: safe 1s linear; background-image: image-set(var(--s)); }
            #t { --u: attr(data-x); transition: --u 100s allow-discrete; background-image: image-set(var(--u)); }
            #t.go { --u: "https://x.test/safe.png"; }
        </style><div id="a" href="https://x.test/secret.png"></div><div id="c"></div>
        <div id="t" data-x="https://x.test/secret.png"></div>"#;
        let source = r#"const bg = id => getComputedStyle(document.getElementById(id)).backgroundImage;
            const seek = (id, t) => document.getElementById(id).getAnimations().forEach(a => a.currentTime = t);
            seek('a', 600); seek('c', 600);
            const mid = bg('a'), control = bg('c');
            seek('a', 3000);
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
            for name in makepad_web_css::declared_longhands("all: initial;") {
                let value = ua_value(&name);
                if !value.is_empty() {
                    decls.push(Declaration { raw: None, value: tokenize(&value), name, important });
                }
            }
        } else {
            let value = ua_value(&d.name);
            decls.push(Declaration { raw: None, value: tokenize(&value), ..d });
        }
    }
}
