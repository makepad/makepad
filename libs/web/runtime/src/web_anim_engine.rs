//! Web Animations engine query/control methods and JS keyframe/timing parsers.
use crate::anim_extra::{parse_composite_str, CompositeOp};
use crate::anim_runtime::{js_tracks, AnimKind, AnimSnapshot, AnimationEngine, JsKeyframe};
use crate::dom_adapter::DomElement;
use crate::js_host::prop;
use crate::tree_build::Styles;
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_css::{
    parse_inline_style, parse_timing_function, tokenize, AnimationDirection, AnimationFillMode,
    AnimationIterationCount, AnimationPlayState, AnimationSpec, ComputedStyle, Declaration, StyleEngine,
    TimingFunction, Token, ViewportCtx,
};
use makepad_web_dom::{Dom, NodeId};
use std::collections::{HashMap, HashSet};

/// Recompute only declarations that retained a currentcolor dependency.
/// Other sampled values on the same element remain in the base of this pass.
pub(crate) fn refresh_currentcolor(style: &mut ComputedStyle, engine: &StyleEngine, vp: ViewportCtx) {
    let Some(ext) = &style.box_style.ext else { return };
    if ext.deferred_colors.is_empty() { return; }
    let decls: Vec<_> = ext.deferred_colors.iter().map(|(prop, value)| Declaration {
        name: prop.name().to_owned(), value: value.to_vec(), important: false,
    }).collect();
    let mut base = style.clone();
    let important = base.box_style.ext.as_mut().unwrap();
    let saved = important.important_props;
    important.important_props = [0; 4];
    let (mut fresh, _) = engine.compute_keyframe_style(&base, Some(style), &decls, vp);
    fresh.box_style.ext.get_or_insert_with(Default::default).important_props = saved;
    *style = fresh;
}

/// Re-evaluates `var()`-dependent properties on nodes whose custom properties
/// were animated, and propagates updated custom properties to descendants.
pub(crate) fn recompute_animated_custom_vars(
    dom: &Dom,
    out: &mut Styles,
    engine: &StyleEngine,
    vp: ViewportCtx,
    mut changed: HashMap<NodeId, Vec<(String, Vec<Token>)>>,
    animated_nodes: &mut HashSet<NodeId>,
) {
    // Visit overlapping subtrees once, always after their animated parent.
    let mut stack: Vec<_> = changed.keys().copied().filter(|&node| {
        !dom.ancestors(node).any(|p| changed.contains_key(&p))
    }).collect();
    while let Some(node) = stack.pop() {
        let mut inline = dom.get_attr(node, "style").map(parse_inline_style).unwrap_or_default();
        if let Some(overrides) = changed.remove(&node) {
            inline.extend(overrides.into_iter().map(|(name, value)| Declaration { name, value, important: false }));
        }
        let parent = dom.parent(node).and_then(|p| out.elements.get(&p));
        let fresh = engine.compute_style(DomElement::new(dom, node), parent, &inline, vp);
        out.elements.insert(node, fresh);
        animated_nodes.insert(node);
        stack.extend(dom.children(node).filter(|&c| dom.element_data(c).is_some()));
    }
}

/// Re-evaluates `lh`-dependent properties on nodes whose `line-height` was animated.
pub(crate) fn recompute_animated_line_height(
    dom: &Dom,
    out: &mut Styles,
    engine: &StyleEngine,
    vp: ViewportCtx,
    lh_nodes: &HashSet<NodeId>,
    animated_nodes: &mut HashSet<NodeId>,
) {
    use makepad_web_css::LineHeight;
    for &node in lh_nodes {
        let Some(lh) = out.elements.get(&node).map(|s| s.inherited.line_height) else { continue };
        let lh_val = match lh {
            LineHeight::Px(px) => format!("{px}px"),
            LineHeight::Number(n) => format!("{n}"),
            LineHeight::Normal => "normal".to_string(),
        };
        let mut inline = dom.get_attr(node, "style").map(parse_inline_style).unwrap_or_default();
        inline.push(Declaration {
            name: "line-height".into(),
            value: tokenize(&lh_val),
            important: false,
        });
        let parent = dom.parent(node).and_then(|p| out.elements.get(&p)).cloned();
        let fresh = engine.compute_style(DomElement::new(dom, node), parent.as_ref(), &inline, vp);
        out.elements.insert(node, fresh);
        animated_nodes.insert(node);
    }
}

pub(crate) fn default_web_spec() -> AnimationSpec {
    AnimationSpec {
        name: String::new(),
        duration_ms: 0.0,
        timing: TimingFunction::Linear,
        delay_ms: 0.0,
        iteration_count: AnimationIterationCount::Finite(1.0),
        direction: AnimationDirection::Normal,
        fill_mode: AnimationFillMode::None,
        play_state: AnimationPlayState::Running,
    }
}

fn is_descendant_or_self(dom: &Dom, node: NodeId, root: NodeId) -> bool {
    let mut cur = Some(node);
    while let Some(n) = cur {
        if n == root { return true; }
        cur = dom.parent(n);
    }
    false
}

impl AnimationEngine {
    pub fn all_ids(&self, target: Option<NodeId>, subtree: bool, dom: &Dom) -> Vec<u64> {
        let matches = |node: NodeId| match target {
            None => true,
            Some(t) if subtree => is_descendant_or_self(dom, node, t),
            Some(t) => node == t,
        };
        let mut out = Vec::new();
        for t in &self.transitions {
            if !t.canceled && matches(t.node) && (t.target == AnimTarget::Element || subtree) { out.push(t.id); }
        }
        for a in &self.animations {
            if !a.canceled && matches(a.node) && (a.target == AnimTarget::Element || subtree) { out.push(a.id); }
        }
        for a in &self.js_animations {
            if !a.canceled && matches(a.node) { out.push(a.id); }
        }
        out
    }

    pub fn snapshot(&self, id: u64, now: f64) -> Option<AnimSnapshot> {
        if let Some(a) = self.animations.iter().find(|a| a.id == id) {
            let ct = if a.canceled { None } else { Some(a.current_time(now)) };
            let play_state = if a.canceled { "idle" }
                else if a.paused_at.is_some() { "paused" }
                else if a.finished || (a.playback_rate > 0.0 && ct.unwrap_or(0.0) >= a.spec.delay_ms + a.duration()) { "finished" }
                else { "running" };
            return Some(AnimSnapshot {
                target: a.target, kind: AnimKind::CssAnimation, node: a.node, name: a.spec.name.clone(),
                anim_id_str: a.anim_id_str.clone(),
                start_time: (!a.canceled && a.paused_at.is_none() && a.hold_time.is_none()).then_some(a.start),
                current_time: ct, playback_rate: a.playback_rate, play_state,
                spec: a.spec.clone(), raw_keyframes: Vec::new(),
            });
        }
        if let Some(t) = self.transitions.iter().find(|t| t.id == id) {
            let ct = if t.canceled { None } else { Some(t.current_time(now)) };
            let end = (t.delay + t.duration).max(0.0);
            let play_state = if t.canceled { "idle" }
                else if t.paused { "paused" }
                else if t.playback_rate > 0.0 && ct.unwrap_or(0.0) >= end { "finished" }
                else { "running" };
            let spec = AnimationSpec {
                name: t.prop.name().into(), duration_ms: t.duration, timing: t.timing, delay_ms: t.delay,
                iteration_count: AnimationIterationCount::Finite(1.0),
                direction: AnimationDirection::Normal, fill_mode: AnimationFillMode::Backwards,
                play_state: if t.paused { AnimationPlayState::Paused } else { AnimationPlayState::Running },
            };
            return Some(AnimSnapshot {
                target: t.target, kind: AnimKind::CssTransition, node: t.node, name: t.prop.name().into(),
                anim_id_str: t.anim_id_str.clone(),
                start_time: (!t.canceled && !t.paused && t.hold_time.is_none()).then_some(t.start - t.delay),
                current_time: ct, playback_rate: t.playback_rate, play_state,
                spec, raw_keyframes: Vec::new(),
            });
        }
        if let Some(a) = self.js_animations.iter().find(|a| a.id == id) {
            let ct = a.current_time(now);
            let end = a.end_time();
            let play_state = if a.canceled || (a.start_time.is_none() && a.hold_time.is_none()) { "idle" }
                else if a.paused { "paused" }
                else if a.finished || (a.playback_rate > 0.0 && ct.unwrap_or(0.0) >= end)
                    || (a.playback_rate < 0.0 && ct.unwrap_or(0.0) <= 0.0) { "finished" }
                else { "running" };
            return Some(AnimSnapshot {
                target: AnimTarget::Element, kind: AnimKind::WebAnimation, node: a.node, name: String::new(),
                anim_id_str: a.anim_id_str.clone(),
                start_time: if a.paused || a.canceled || a.hold_time.is_some() { None } else { a.start_time },
                current_time: ct, playback_rate: a.playback_rate, play_state,
                spec: a.spec.clone(), raw_keyframes: a.raw_keyframes.clone(),
            });
        }
        None
    }

    pub fn set_anim_id_str(&mut self, id: u64, s: String) {
        if let Some(a) = self.animations.iter_mut().find(|a| a.id == id) { a.anim_id_str = s; return; }
        if let Some(t) = self.transitions.iter_mut().find(|t| t.id == id) { t.anim_id_str = s; return; }
        if let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) { a.anim_id_str = s; }
    }

    pub fn set_playback_rate(&mut self, id: u64, rate: f64, now: f64) -> bool {
        if let Some(a) = self.animations.iter_mut().find(|a| a.id == id) {
            let ct = a.current_time(now);
            a.playback_rate = rate;
            if rate == 0.0 || a.paused_at.is_some() { a.hold_time = Some(ct); }
            else { a.hold_time = None; a.start = now - ct / rate; }
            self.last_sampled_ms = None;
            return true;
        }
        if let Some(t) = self.transitions.iter_mut().find(|t| t.id == id) {
            let ct = t.current_time(now);
            t.playback_rate = rate;
            if rate == 0.0 || t.paused { t.hold_time = Some(ct); }
            else { t.hold_time = None; t.start = now - ct / rate + t.delay; }
            self.last_sampled_ms = None;
            return true;
        }
        if let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) {
            let ct = a.current_time(now).unwrap_or(0.0);
            a.playback_rate = rate;
            if rate == 0.0 || a.paused { a.hold_time = Some(ct); }
            else { a.hold_time = None; a.start_time = Some(now - ct / rate); }
            self.last_sampled_ms = None;
            return true;
        }
        false
    }

    pub fn set_current_time(&mut self, id: u64, time: Option<f64>, now: f64) -> bool {
        if let Some(a) = self.animations.iter_mut().find(|a| a.id == id) {
            match time {
                Some(ct) => {
                    a.canceled = false;
                    let end = (a.spec.delay_ms + a.duration()).max(0.0);
                    a.finished = a.playback_rate > 0.0 && ct >= end;
                    if a.paused_at.is_some() || a.playback_rate == 0.0 || a.finished { a.hold_time = Some(ct); }
                    else { a.hold_time = None; a.start = now - ct / a.playback_rate; }
                }
                None => { a.canceled = true; a.hold_time = None; }
            }
            self.last_sampled_ms = None;
            return true;
        }
        if let Some(t) = self.transitions.iter_mut().find(|t| t.id == id) {
            match time {
                Some(ct) => {
                    t.canceled = false;
                    if t.paused || t.playback_rate == 0.0 { t.hold_time = Some(ct); }
                    else { t.hold_time = None; t.start = now - ct / t.playback_rate + t.delay; }
                }
                None => { t.canceled = true; t.hold_time = None; }
            }
            self.last_sampled_ms = None;
            return true;
        }
        if let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) {
            match time {
                Some(ct) => {
                    a.canceled = false;
                    let end = a.end_time();
                    a.finished = (a.playback_rate > 0.0 && ct >= end) || (a.playback_rate < 0.0 && ct <= 0.0);
                    if a.paused || a.playback_rate == 0.0 || a.finished { a.hold_time = Some(ct); }
                    else { a.hold_time = None; a.start_time = Some(now - ct / a.playback_rate); }
                }
                None => { a.canceled = true; a.hold_time = None; a.start_time = None; }
            }
            self.last_sampled_ms = None;
            return true;
        }
        false
    }

    pub fn set_start_time(&mut self, id: u64, time: Option<f64>, now: f64) -> bool {
        if let Some(a) = self.animations.iter_mut().find(|a| a.id == id) {
            if let Some(st) = time { a.start = st; a.hold_time = None; a.paused_at = None; a.canceled = false; }
            else { let ct = a.current_time(now); a.hold_time = Some(ct); a.paused_at = Some(now); }
            self.last_sampled_ms = None;
            return true;
        }
        if let Some(t) = self.transitions.iter_mut().find(|t| t.id == id) {
            if let Some(st) = time { t.start = st + t.delay; t.hold_time = None; t.paused = false; t.canceled = false; }
            else { let ct = t.current_time(now); t.hold_time = Some(ct); t.paused = true; }
            self.last_sampled_ms = None;
            return true;
        }
        if let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) {
            if let Some(st) = time { a.start_time = Some(st); a.hold_time = None; a.paused = false; a.canceled = false; }
            else { let ct = a.current_time(now).unwrap_or(0.0); a.hold_time = Some(ct); a.paused = true; a.start_time = None; }
            self.last_sampled_ms = None;
            return true;
        }
        false
    }

    /// Returns `Some((finished_now, canceled_now))`.
    pub fn control(&mut self, id: u64, action: &str, now: f64) -> Option<(bool, bool)> {
        let mut res = None;
        if let Some(a) = self.animations.iter_mut().find(|a| a.id == id) {
            let end = (a.spec.delay_ms + a.duration()).max(0.0);
            match action {
                "play" => {
                    let ct = if a.finished && a.playback_rate > 0.0 { 0.0 }
                        else if a.finished && a.playback_rate < 0.0 { end }
                        else { a.current_time(now) };
                    a.canceled = false; a.paused_at = None; a.finished = false;
                    if a.playback_rate == 0.0 { a.hold_time = Some(ct); }
                    else { a.hold_time = None; a.start = now - ct / a.playback_rate; }
                    res = Some((false, false));
                }
                "pause" => {
                    let ct = a.current_time(now);
                    a.hold_time = Some(ct); a.paused_at = Some(now);
                    res = Some((false, false));
                }
                "cancel" => {
                    a.canceled = true; a.hold_time = None; a.paused_at = None; a.finished = false;
                    res = Some((false, true));
                }
                "finish" => {
                    let target = if a.playback_rate >= 0.0 { end } else { 0.0 };
                    a.hold_time = Some(target); a.paused_at = None; a.canceled = false; a.finished = true;
                    res = Some((true, false));
                }
                "reverse" => {
                    let ct = a.current_time(now);
                    a.playback_rate = -a.playback_rate;
                    a.canceled = false; a.paused_at = None; a.finished = false;
                    if a.playback_rate == 0.0 { a.hold_time = Some(ct); }
                    else { a.hold_time = None; a.start = now - ct / a.playback_rate; }
                    res = Some((false, false));
                }
                _ => {}
            }
        } else if let Some(t) = self.transitions.iter_mut().find(|t| t.id == id) {
            let end = (t.delay + t.duration).max(0.0);
            match action {
                "play" => {
                    let ct = t.current_time(now);
                    t.canceled = false; t.paused = false;
                    if t.playback_rate == 0.0 { t.hold_time = Some(ct); }
                    else { t.hold_time = None; t.start = now - ct / t.playback_rate + t.delay; }
                    res = Some((false, false));
                }
                "pause" => { t.hold_time = Some(t.current_time(now)); t.paused = true; res = Some((false, false)); }
                "cancel" => { t.canceled = true; t.hold_time = None; t.paused = false; res = Some((false, true)); }
                "finish" => {
                    let target = if t.playback_rate >= 0.0 { end } else { 0.0 };
                    t.hold_time = Some(target); t.paused = false; t.canceled = false;
                    res = Some((true, false));
                }
                "reverse" => {
                    let ct = t.current_time(now);
                    t.playback_rate = -t.playback_rate; t.canceled = false; t.paused = false;
                    if t.playback_rate == 0.0 { t.hold_time = Some(ct); }
                    else { t.hold_time = None; t.start = now - ct / t.playback_rate + t.delay; }
                    res = Some((false, false));
                }
                _ => {}
            }
        } else if let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) {
            let end = a.end_time();
            match action {
                "play" => {
                    let ct = if a.canceled || (a.finished && a.playback_rate > 0.0) { 0.0 }
                        else if a.finished && a.playback_rate < 0.0 { end }
                        else { a.current_time(now).unwrap_or(0.0) };
                    a.canceled = false; a.paused = false; a.finished = false;
                    if a.playback_rate == 0.0 { a.hold_time = Some(ct); a.start_time = None; }
                    else { a.hold_time = None; a.start_time = Some(now - ct / a.playback_rate); }
                    res = Some((false, false));
                }
                "pause" => {
                    let ct = a.current_time(now).unwrap_or(0.0);
                    a.hold_time = Some(ct); a.paused = true; a.canceled = false;
                    res = Some((false, false));
                }
                "cancel" => {
                    a.canceled = true; a.hold_time = None; a.start_time = None; a.paused = false; a.finished = false;
                    res = Some((false, true));
                }
                "finish" => {
                    let target = if a.playback_rate >= 0.0 { end } else { 0.0 };
                    a.hold_time = Some(target); a.paused = false; a.canceled = false; a.finished = true;
                    res = Some((true, false));
                }
                "reverse" => {
                    let ct = a.current_time(now).unwrap_or(0.0);
                    a.playback_rate = -a.playback_rate;
                    a.canceled = false; a.paused = false; a.finished = false;
                    if a.playback_rate == 0.0 { a.hold_time = Some(ct); a.start_time = None; }
                    else { a.hold_time = None; a.start_time = Some(now - ct / a.playback_rate); }
                    res = Some((false, false));
                }
                _ => {}
            }
        }
        if res.is_some() { self.last_sampled_ms = None; }
        res
    }

    pub fn update_js_keyframes(
        &mut self,
        id: u64,
        kfs: Vec<JsKeyframe>,
        raw: Vec<(Option<f32>, Vec<(String, String)>)>,
        dom: &Dom,
        base_styles: &Styles,
        shown: &Styles,
        engine: &StyleEngine,
        vp: ViewportCtx,
    ) -> bool {
        let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) else { return false };
        a.keyframes = kfs;
        a.raw_keyframes = raw;
        // The base styles are sparse: an element without one shows its base style.
        let base_of = |n: NodeId| base_styles.elements.get(&n).or_else(|| shown.elements.get(&n));
        if let Some(base) = base_of(a.node) {
            let parent = dom.parent(a.node).and_then(base_of);
            let (tracks, custom_tracks) = js_tracks(dom, a.node, engine, &a.keyframes, base, parent, vp);
            a.tracks = tracks;
            a.custom_tracks = custom_tracks;
        }
        self.last_sampled_ms = None;
        true
    }

    pub fn update_js_spec(&mut self, id: u64, spec: AnimationSpec) -> bool {
        if let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) {
            a.spec = spec;
            a.finished = false;
            self.last_sampled_ms = None;
            return true;
        }
        if let Some(a) = self.animations.iter_mut().find(|a| a.id == id) {
            a.spec = spec;
            a.spec_override = true;
            a.finished = false;
            self.last_sampled_ms = None;
            return true;
        }
        false
    }

    pub fn update_js_composite(&mut self, id: u64, composite: CompositeOp) -> bool {
        let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) else { return false };
        a.composite = composite;
        self.last_sampled_ms = None;
        true
    }
}

// ----- Keyframe & timing parsers -----

pub(crate) fn keyframe_css_prop(key: &str) -> Option<String> {
    if matches!(key, "offset" | "easing" | "composite" | "computedOffset") { return None; }
    if key.starts_with("--") { return Some(key.to_string()); }
    if key == "cssFloat" || key == "float" { return Some("float".into()); }
    if key == "cssOffset" { return Some("offset".into()); }
    if key.is_empty() || !key.is_ascii() { return None; }
    let mut out = String::with_capacity(key.len() + 4);
    for c in key.chars() {
        if c.is_ascii_uppercase() { out.push('-'); out.push(c.to_ascii_lowercase()); }
        else { out.push(c); }
    }
    if let Some(rest) = out.strip_prefix("webkit-") {
        return Some(format!("-webkit-{rest}"));
    }
    Some(out)
}

fn own_enum_string_keys(cx: &mut JsContext, obj: ObjId) -> JsResult<Vec<(String, JsValue)>> {
    let keys = cx.mop_own_keys(obj)?;
    cx.root_atoms(&keys);
    let mut out = Vec::new();
    for key in keys {
        if cx.vm.atoms.is_symbol(key) { continue; }
        let is_enum = cx.vm.own_flags(obj, key).is_none_or(|f| f.0 & PropFlags::ENUMERABLE != 0);
        if !is_enum { continue; }
        let name = cx.vm.atoms.to_rc(key).to_string();
        let val = cx.get_v(JsValue::from_obj(obj), key)?;
        out.push((name, val));
    }
    Ok(out)
}

fn is_array_like(cx: &mut JsContext, v: JsValue) -> bool {
    v.as_obj().is_some_and(|o| matches!(cx.vm.heap.obj(o).kind, ObjectKind::Array { .. }))
}

fn array_len(cx: &mut JsContext, v: JsValue) -> JsResult<usize> {
    let lv = prop(cx, v, "length")?;
    Ok((cx.to_number(lv)? as usize).min(1024))
}

fn parse_easing_str(s: &str) -> Option<TimingFunction> {
    if s.trim().eq_ignore_ascii_case("linear") { return Some(TimingFunction::Linear); }
    parse_timing_function(&tokenize(s))
}

fn parse_offset_val(cx: &mut JsContext, v: JsValue) -> JsResult<Option<f32>> {
    if v.is_nullish() { return Ok(None); }
    let n = cx.to_number(v)?;
    if !n.is_finite() || !(0.0..=1.0).contains(&n) {
        return Err(cx.vm.type_error("Keyframe offset must be between 0 and 1"));
    }
    Ok(Some(n as f32))
}

fn parse_kf_decl(css_prop: &str, s: &str) -> Vec<Declaration> {
    if css_prop == "opacity" && s.trim().eq_ignore_ascii_case("auto") {
        return parse_inline_style("opacity: 1");
    }
    parse_inline_style(&format!("{css_prop}: {s}"))
}

pub(crate) fn parse_keyframes(
    cx: &mut JsContext,
    val: JsValue,
) -> JsResult<(Vec<JsKeyframe>, Vec<(Option<f32>, Vec<(String, String)>)>)> {
    if val.is_nullish() { return Ok((Vec::new(), Vec::new())); }
    let Some(obj) = val.as_obj() else {
        return Err(cx.vm.type_error("Keyframes must be an object or array"));
    };
    let mut kfs = Vec::new();
    let mut raw = Vec::new();
    if is_array_like(cx, val) {
        let len = array_len(cx, val)?;
        for i in 0..len {
            let item = prop(cx, val, &i.to_string())?;
            let Some(ko) = item.as_obj() else { continue };
            let mut offset = None;
            let mut timing = None;
            let mut composite = None;
            let mut decls = Vec::new();
            let mut pairs = Vec::new();
            for (k, v) in own_enum_string_keys(cx, ko)? {
                if k == "offset" {
                    offset = parse_offset_val(cx, v)?;
                } else if k == "easing" {
                    if !v.is_undefined() {
                        let s = cx.to_string(v)?.to_string();
                        timing = parse_easing_str(&s);
                    }
                } else if k == "composite" {
                    if !v.is_nullish() {
                        let s = cx.to_string(v)?.to_string();
                        if !s.eq_ignore_ascii_case("auto") {
                            composite = parse_composite_str(&s);
                        }
                    }
                } else if let Some(css_prop) = keyframe_css_prop(&k) {
                    if v.is_nullish() { continue; }
                    let s = cx.to_string(v)?.to_string();
                    decls.extend(parse_kf_decl(&css_prop, &s));
                    pairs.push((k, s));
                }
            }
            kfs.push(JsKeyframe { offset, decls, timing, composite });
            raw.push((offset, pairs));
        }
    } else {
        let entries = own_enum_string_keys(cx, obj)?;
        let mut offsets: Vec<Option<f32>> = Vec::new();
        let mut easings: Vec<Option<TimingFunction>> = Vec::new();
        let mut composites: Vec<Option<CompositeOp>> = Vec::new();
        let mut prop_lists: Vec<(String, String, Vec<String>)> = Vec::new();
        for (k, v) in entries {
            if k == "offset" {
                if is_array_like(cx, v) {
                    for i in 0..array_len(cx, v)? {
                        let item = prop(cx, v, &i.to_string())?;
                        offsets.push(parse_offset_val(cx, item)?);
                    }
                } else if !v.is_nullish() {
                    offsets.push(parse_offset_val(cx, v)?);
                }
            } else if k == "easing" {
                if is_array_like(cx, v) {
                    for i in 0..array_len(cx, v)? {
                        let item = prop(cx, v, &i.to_string())?;
                        let s = cx.to_string(item)?.to_string();
                        easings.push(parse_easing_str(&s));
                    }
                } else if !v.is_undefined() {
                    let s = cx.to_string(v)?.to_string();
                    easings.push(parse_easing_str(&s));
                }
            } else if k == "composite" {
                if is_array_like(cx, v) {
                    for i in 0..array_len(cx, v)? {
                        let item = prop(cx, v, &i.to_string())?;
                        let s = cx.to_string(item)?.to_string();
                        composites.push(if s.eq_ignore_ascii_case("auto") { None } else { parse_composite_str(&s) });
                    }
                } else if !v.is_nullish() {
                    let s = cx.to_string(v)?.to_string();
                    composites.push(if s.eq_ignore_ascii_case("auto") { None } else { parse_composite_str(&s) });
                }
            } else if let Some(css_prop) = keyframe_css_prop(&k) {
                let mut vals = Vec::new();
                if is_array_like(cx, v) {
                    for i in 0..array_len(cx, v)? {
                        let item = prop(cx, v, &i.to_string())?;
                        if !item.is_nullish() { vals.push(cx.to_string(item)?.to_string()); }
                    }
                } else if !v.is_nullish() {
                    vals.push(cx.to_string(v)?.to_string());
                }
                if !vals.is_empty() {
                    prop_lists.push((k, css_prop, vals));
                }
            }
        }
        let max_len = prop_lists.iter().map(|(_, _, vs)| vs.len()).max().unwrap_or(0);
        for i in 0..max_len {
            let off = offsets.get(i).copied().flatten().or_else(|| {
                if max_len == 1 { Some(1.0) } else { Some(i as f32 / (max_len - 1) as f32) }
            });
            let timing = if easings.is_empty() { None } else { easings[i % easings.len()] };
            let composite = if composites.is_empty() { None } else { composites[i % composites.len()] };
            let mut decls = Vec::new();
            let mut pairs = Vec::new();
            for (js_k, css_prop, vs) in &prop_lists {
                if vs.len() == max_len {
                    let s = &vs[i];
                    decls.extend(parse_kf_decl(&css_prop, &s));
                    pairs.push((js_k.clone(), s.clone()));
                }
            }
            kfs.push(JsKeyframe { offset: off, decls, timing, composite });
            raw.push((off, pairs));
        }
        for (js_k, css_prop, vs) in &prop_lists {
            if vs.len() == max_len { continue; }
            let n = vs.len();
            for (j, s) in vs.iter().enumerate() {
                let off = Some(if n == 1 { 1.0 } else { j as f32 / (n - 1) as f32 });
                let decls = parse_kf_decl(css_prop, s);
                let timing = if easings.is_empty() { None } else { easings[j % easings.len()] };
                let composite = if composites.is_empty() { None } else { composites[j % composites.len()] };
                kfs.push(JsKeyframe { offset: off, decls, timing, composite });
                raw.push((off, vec![(js_k.clone(), s.clone())]));
            }
        }
    }
    Ok((kfs, raw))
}

pub(crate) fn parse_timing(
    cx: &mut JsContext,
    val: JsValue,
    spec: &mut AnimationSpec,
    id_out: Option<&mut String>,
) -> JsResult<()> {
    if val.is_nullish() { return Ok(()); }
    if val.is_number() {
        let d = cx.to_number(val)?;
        if d.is_nan() || d < 0.0 { return Err(cx.vm.type_error("Invalid animation duration")); }
        spec.duration_ms = d;
        return Ok(());
    }
    if !val.is_object() { return Ok(()); }
    let dur = prop(cx, val, "duration")?;
    if !dur.is_undefined() {
        if dur.is_string() {
            let s = cx.to_string(dur)?.to_string();
            if s != "auto" {
                let d = s.parse::<f64>().unwrap_or(f64::NAN);
                if d.is_nan() || d < 0.0 { return Err(cx.vm.type_error("Invalid animation duration")); }
                spec.duration_ms = d;
            }
        } else {
            let d = cx.to_number(dur)?;
            if d.is_nan() || d < 0.0 { return Err(cx.vm.type_error("Invalid animation duration")); }
            spec.duration_ms = d;
        }
    }
    let delay = prop(cx, val, "delay")?;
    if !delay.is_undefined() {
        let d = cx.to_number(delay)?;
        if d.is_finite() { spec.delay_ms = d; }
    }
    let iter = prop(cx, val, "iterations")?;
    if !iter.is_undefined() {
        let n = cx.to_number(iter)?;
        if n.is_nan() || n < 0.0 { return Err(cx.vm.type_error("Invalid animation iterations")); }
        spec.iteration_count = if n.is_infinite() { AnimationIterationCount::Infinite } else { AnimationIterationCount::Finite(n as f32) };
    }
    let dir = prop(cx, val, "direction")?;
    if !dir.is_undefined() {
        spec.direction = match cx.to_string(dir)?.as_ref() {
            "reverse" => AnimationDirection::Reverse,
            "alternate" => AnimationDirection::Alternate,
            "alternate-reverse" => AnimationDirection::AlternateReverse,
            _ => AnimationDirection::Normal,
        };
    }
    let fill = prop(cx, val, "fill")?;
    if !fill.is_undefined() {
        spec.fill_mode = match cx.to_string(fill)?.as_ref() {
            "forwards" => AnimationFillMode::Forwards,
            "backwards" => AnimationFillMode::Backwards,
            "both" => AnimationFillMode::Both,
            _ => AnimationFillMode::None,
        };
    }
    let easing = prop(cx, val, "easing")?;
    if !easing.is_undefined() {
        let s = cx.to_string(easing)?.to_string();
        if let Some(tf) = parse_easing_str(&s) { spec.timing = tf; }
        else { return Err(cx.vm.type_error("Invalid animation easing")); }
    }
    if let Some(id_str) = id_out {
        let id = prop(cx, val, "id")?;
        if !id.is_undefined() { *id_str = cx.to_string(id)?.to_string(); }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum AnimTarget { Element, Before, After }

impl AnimTarget {
    pub fn pseudo(self) -> Option<&'static str> {
        match self { Self::Element => None, Self::Before => Some("::before"), Self::After => Some("::after") }
    }
    pub fn styles(self, styles: &Styles) -> &HashMap<NodeId, ComputedStyle> {
        match self { Self::Element => &styles.elements, Self::Before => &styles.before, Self::After => &styles.after }
    }
    pub fn styles_mut(self, styles: &mut Styles) -> &mut HashMap<NodeId, ComputedStyle> {
        match self { Self::Element => &mut styles.elements, Self::Before => &mut styles.before, Self::After => &mut styles.after }
    }
}
