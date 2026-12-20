//! What script sees of an animation beyond its style: which effects outlive
//! their sample, the pending state, composite order, computed keyframes and
//! replaced effects. A submodule of `anim_runtime.rs`.
#![forbid(unsafe_code)]

use super::*;
use crate::web_anim_engine::default_web_spec;
use makepad_web_css::AnimationFillMode;

/// The timing fields of a CSS animation a script has set (CSS Animations 2 §4.1).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SpecFields(u8);

impl SpecFields {
    pub(crate) const DURATION: Self = Self(1);
    pub(crate) const DELAY: Self = Self(2);
    pub(crate) const ITERATIONS: Self = Self(4);
    pub(crate) const DIRECTION: Self = Self(8);
    pub(crate) const FILL: Self = Self(16);
    pub(crate) const ALL: Self = Self(31);

    pub(crate) fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
    fn has(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
    /// Takes `style` into `spec`, except the fields script owns.
    pub(crate) fn merge(self, spec: &mut AnimationSpec, style: AnimationSpec) {
        let held = std::mem::replace(spec, style);
        if self.has(Self::DURATION) { spec.duration_ms = held.duration_ms; }
        if self.has(Self::DELAY) { spec.delay_ms = held.delay_ms; }
        if self.has(Self::ITERATIONS) { spec.iteration_count = held.iteration_count; }
        if self.has(Self::DIRECTION) { spec.direction = held.direction; }
        if self.has(Self::FILL) { spec.fill_mode = held.fill_mode; }
    }
}

/// Script keyframes standing in for a transition's two styles.
#[derive(Clone)]
pub(crate) struct TransitionKeyframes {
    tracks: Arc<Vec<Track>>,
}

impl TransitionKeyframes {
    pub(super) fn apply(&self, progress: f32, out: &mut ComputedStyle) {
        let position = SamplePosition { iteration: 0., value: progress, before_flag: false, in_effect: true };
        apply_tracks(TimingFunction::Linear, CompositeOp::Replace, &self.tracks, position, out);
    }
}

/// A new effect for an existing animation.
pub(crate) struct ReplacementEffect {
    pub keyframes: Vec<JsKeyframe>,
    pub spec: AnimationSpec,
    pub composite: CompositeOp,
}

/// True when an ancestor, or a pseudo-element's own element, generates no box.
/// An ancestor whose `display` is still transitioning to `none` has one.
pub(super) fn in_hidden_subtree(dom: &Dom, node: NodeId, target: AnimTarget, new: &Styles, current: &Styles) -> bool {
    let first = if target == AnimTarget::Element { dom.parent(node) } else { Some(node) };
    std::iter::successors(first, |&n| dom.parent(n)).any(|n| {
        let Some(style) = new.elements.get(&n) else { return false };
        if style.box_style.display != Display::None {
            return false;
        }
        let shown = current.elements.get(&n).is_some_and(|s| s.box_style.display != Display::None);
        let exits = style.box_style.anim.as_deref().is_some_and(|anim| {
            anim.resolved_transitions().iter().enumerate().rev().find(|(_, s)| s.property.matches(PropId::Display))
                .is_some_and(|(i, s)| lists::allows_discrete(anim, i) && s.duration_ms + s.delay_ms > 0.)
        });
        !(shown && exits)
    })
}

/// Child positions from the root: the order of two such paths is tree order.
fn tree_path(dom: &Dom, node: NodeId) -> Vec<usize> {
    let mut path = Vec::new();
    let mut cur = node;
    while let Some(parent) = dom.parent(cur) {
        path.push(dom.children(parent).position(|c| c == cur).unwrap_or(0));
        cur = parent;
    }
    path.reverse();
    path
}

impl AnimationEngine {
    pub(crate) fn is_pending(&self, id: u64) -> bool {
        self.pending_ready.contains(&id)
    }

    /// A style change paused or resumed `id`: it is pending again with a new promise.
    pub(super) fn restart_ready(&mut self, id: u64) {
        if !self.pending_ready.contains(&id) {
            self.pending_ready.push(id);
            if self.observed.contains(&id) {
                self.ready_stale.insert(id);
            }
        }
    }

    /// A script seek or start time completes the pending task.
    pub(crate) fn complete_pending(&mut self, id: u64) {
        if let Some(at) = self.pending_ready.iter().position(|&p| p == id) {
            self.pending_ready.remove(at);
            self.ready_due.push(id);
        }
    }

    pub(super) fn apply_play_state(&self, a: &mut ActiveAnimation, state: AnimationPlayState, now: f64) {
        if state == AnimationPlayState::Paused {
            a.paused_at.get_or_insert(now);
        } else if let Some(pause) = a.paused_at.take() {
            match a.hold_time {
                None => a.start += now - pause,
                Some(held) if a.playback_rate != 0. && !a.finished => {
                    a.start = now - held / a.playback_rate;
                    a.hold_time = None;
                }
                Some(_) => {}
            }
        }
    }

    /// Takes the transitions at `indices` (ascending) out of the running list,
    /// keeping those script can still reach.
    pub(super) fn retire(&mut self, indices: Vec<usize>) {
        for index in indices.into_iter().rev() {
            let t = self.transitions.remove(index);
            if self.observed.contains(&t.id) {
                self.retired.push(t);
            }
        }
    }

    /// Notes the box of `node` when `style` is what first renders it, for the container passes of
    /// the same style change.
    pub(crate) fn note_rendered(&mut self, node: NodeId, target: AnimTarget, shown: &Styles, style: &ComputedStyle) {
        if style.box_style.display != Display::None
            && target.styles(shown).get(&node).is_none_or(|s| s.box_style.display == Display::None)
        {
            self.first_rendered.insert((node, target));
        }
    }

    /// [`Self::note_rendered`] for every box of `new`.
    pub(crate) fn note_all_rendered(&mut self, shown: &Styles, new: &Styles) {
        for target in TARGETS {
            for (node, style) in target.styles(new).iter() { self.note_rendered(node, target, shown, style); }
        }
    }

    /// Takes back the style and the transitions an earlier pass of this style change gave the
    /// boxes it renders first (`all` of them on the page's first render): those have no
    /// before-change style, whatever the container sizes turn out to be.
    pub(crate) fn forget_first_rendered(
        &mut self, dom: &Dom, base: &mut Styles, shown: &mut Styles, new: &Styles, all: bool, now: f64,
    ) {
        if !all && self.first_rendered.is_empty() { return; }
        let noted = std::mem::take(&mut self.first_rendered);
        let first = |node: NodeId, target: AnimTarget| all || noted.contains(&(node, target))
            || std::iter::once(node).chain(dom.ancestors(node)).any(|n| noted.contains(&(n, AnimTarget::Element)));
        for target in TARGETS {
            for (node, _) in target.styles(new).iter().filter(|&(n, s)| s.box_style.anim.is_some() && first(n, target)) {
                target.styles_mut(shown).remove(&node);
                target.styles_mut(base).remove(&node);
            }
        }
        self.pseudo_base.retain(|&(node, target), _| !first(node, target));
        let (gone, kept): (Vec<_>, _) = std::mem::take(&mut self.transitions).into_iter().partition(|t| first(t.node, t.target));
        self.transitions = kept;
        for mut t in gone {
            t.cancel(&mut self.pending_events, now);
            self.retire_canceled(&t);
        }
        self.first_rendered = noted;
    }

    /// Keeps a transition a style change canceled, if script holds it.
    pub(crate) fn retire_canceled(&mut self, t: &ActiveTransition) {
        if self.observed.contains(&t.id) {
            let mut t = t.clone();
            t.canceled = true;
            t.hold_time = None;
            self.canceled_ids.push(t.id);
            self.retired.push(t);
        }
    }

    /// Ends a CSS animation its element no longer runs, keeping it if script holds it.
    pub(super) fn drop_animation(&mut self, mut a: ActiveAnimation, now: f64) {
        a.cancel(&mut self.pending_events, now);
        if self.observed.contains(&a.id) {
            self.canceled_ids.push(a.id);
            (a.canceled, a.hold_time, a.paused_at) = (true, None, None);
            self.retired_animations.push(a);
        }
    }

    /// `node` is leaving its parent: what runs on it and in it ends with the next style update.
    pub(crate) fn note_removed(&mut self, node: NodeId) {
        if self.transitions.is_empty() && self.animations.is_empty() { return; }
        self.removed.insert(node);
        self.last_sampled_ms = None;
    }

    fn within(dom: &Dom, roots: &FastSet<NodeId>, node: NodeId) -> bool {
        std::iter::successors(Some(node), |&n| dom.parent(n).or_else(|| dom.shadow_host(n))).any(|n| roots.contains(&n))
    }

    /// A removal may be followed by insertion in the same style change. A live
    /// CSS animation needs to restart, and a retargeted, pseudo, inherited, or
    /// co-animated effect falls back to the full reconcile. A plain element
    /// transition ending on a moved box restores its recorded base style inline.
    pub(crate) fn end_detached(&mut self, dom: &Dom, doc: NodeId, base: &mut Styles, styles: &mut Styles, now: f64) -> bool {
        let attached = |node| dom.composed_root(node) == doc;
        let mut restore = Vec::new();
        if !self.removed.is_empty() {
            let needs_style = |owner, target: Option<NodeId>| Self::within(dom, &self.removed, owner)
                && (attached(owner) || target.is_some_and(attached));
            if self.animations.iter().any(|a| a.free == 0 && needs_style(a.node, a.shown_on())) {
                return false;
            }
            for t in &self.transitions {
                if !needs_style(t.node, t.shown_on()) { continue; }
                let plain = t.target == AnimTarget::Element
                    && t.shown_on() == Some(t.node)
                    && base.elements.contains_key(&t.node)
                    && !self.animations.iter().any(|a| a.node == t.node || a.shown_on() == Some(t.node))
                    && !self.inherit_links.iter().any(|&(_, parent, _)| parent == t.node);
                if !plain { return false; }
                restore.push(t.node);
            }
            self.end_removed(dom, now);
        }
        // Script-owned effects can survive removal. Leave their styles to the
        // full reconcile, including any inherited samples in the subtree.
        if crate::anim_patch::effect_nodes(self).any(|n| !attached(n)) { return false; }
        for n in restore {
            if let Some(style) = base.elements.get_arc(&n) {
                styles.elements.insert_arc(n, Arc::clone(style));
            }
            if !crate::anim_patch::effect_nodes(self).any(|e| e == n) {
                self.animated_nodes.remove(&n);
            }
        }
        self.animated_nodes.retain(|&n| attached(n));
        self.pseudo_base.retain(|&(n, _), _| attached(n));
        self.marker_base.retain(|&n, _| attached(n));
        self.inherit_links.retain(|&(child, parent, _)| attached(child) && attached(parent));
        let gone: Vec<_> = base.elements.keys().filter(|&n| !attached(n)).collect();
        for n in gone { base.elements.remove(&n); }
        true
    }

    /// Ends what ran in the subtrees that left their parent.
    pub(crate) fn end_removed(&mut self, dom: &Dom, now: f64) {
        if self.removed.is_empty() { return; }
        let removed = std::mem::take(&mut self.removed);
        self.cancel_within(&removed, true, dom, now);
    }

    /// Cancels the transitions, and with `animations` the CSS animations, on and in the elements
    /// `roots`; returns the boxes the transitions ran on.
    pub(super) fn cancel_within(&mut self, roots: &FastSet<NodeId>, animations: bool, dom: &Dom, now: f64) -> Vec<(NodeId, AnimTarget)> {
        let within = |node| Self::within(dom, roots, node);
        let (gone, kept): (Vec<_>, Vec<_>) = self.transitions.drain(..).partition(|t| within(t.node));
        self.transitions = kept;
        let boxes = gone.iter().map(|t| (t.node, t.target)).collect();
        for mut t in gone {
            t.cancel(&mut self.pending_events, now);
            self.retire_canceled(&t);
        }
        if animations {
            let (gone, kept): (Vec<_>, Vec<_>) = self.animations.drain(..).partition(|a| a.free == 0 && within(a.node));
            self.animations = kept;
            for a in gone { self.drop_animation(a, now); }
        }
        boxes
    }

    /// Brings a finished or canceled transition, or an animation its element no longer names,
    /// back for a script seek or play.
    pub(crate) fn unretire(&mut self, id: u64) {
        if let Some(at) = self.retired_animations.iter().position(|a| a.id == id) {
            let mut a = self.retired_animations.remove(at);
            if a.free == 0 { a.free = self.fresh_id(); }
            self.animations.push(a);
        }
        if let Some(at) = self.retired.iter().position(|t| t.id == id) {
            let t = self.retired.remove(at);
            self.transitions.push(t);
        }
    }

    pub(crate) fn transition(&self, id: u64) -> Option<&ActiveTransition> {
        self.transitions.iter().chain(&self.retired).find(|t| t.id == id)
    }

    /// The relevant animations of `target` (all with `None`) in composite order:
    /// transitions, then CSS animations, then script animations.
    pub(crate) fn all_ids(&self, target: Option<NodeId>, subtree: bool, dom: &Dom, now: f64) -> Vec<u64> {
        let matches = |node: Option<NodeId>| node.is_some_and(|node| match target {
            None => true,
            Some(t) if subtree => node == t || dom.ancestors(node).any(|a| a == t),
            Some(t) => node == t,
        });
        let mut transitions: Vec<_> = self.transitions.iter()
            .filter(|t| !t.canceled && matches(t.shown_on()) && (t.target == AnimTarget::Element || subtree))
            .map(|t| ((tree_path(dom, t.node), t.target, t.generation, t.name()), t.id))
            .collect();
        transitions.sort();
        // A finished animation that no longer fills is not relevant.
        let fills = |spec: &AnimationSpec| matches!(spec.fill_mode, AnimationFillMode::Forwards | AnimationFillMode::Both);
        let mut animations: Vec<_> = self.animations.iter()
            .filter(|a| !a.canceled && matches(a.shown_on()) && (a.target == AnimTarget::Element || subtree))
            .filter(|a| fills(&a.spec) || a.playback_rate < 0. || a.current_time(now) < a.spec.delay_ms + a.duration())
            .map(|a| ((a.free, tree_path(dom, a.node), a.target), a.id))
            .collect();
        animations.sort_by(|a, b| a.0.cmp(&b.0));
        let script = self.js_animations.iter()
            .filter(|a| !a.canceled && matches((!a.untargeted).then_some(a.node)))
            .filter(|a| fills(&a.spec) || a.playback_rate < 0. || a.current_time(now).is_none_or(|t| t < a.end_time()))
            .map(|a| a.id);
        transitions.into_iter().map(|t| t.1).chain(animations.into_iter().map(|a| a.1)).chain(script).collect()
    }

    pub(crate) fn composite_of(&self, id: u64) -> &'static str {
        let op = self.animations.iter().find(|a| a.id == id).map(|a| a.composite)
            .or_else(|| self.js_animations.iter().find(|a| a.id == id).map(|a| a.composite));
        op.map_or("replace", composite_name)
    }

    /// The element the effect of a CSS animation or transition shows on, for its underlying style.
    pub(crate) fn css_target(&self, id: u64) -> Option<(NodeId, AnimTarget)> {
        let (node, target) = self.css_animation(id).map(|a| (a.shown_on(), a.target))
            .or_else(|| self.transition(id).map(|t| (t.shown_on(), t.target)))?;
        Some((node?, target))
    }

    /// The CSS animation `id`, also one that ended while script holds it.
    pub(crate) fn css_animation(&self, id: u64) -> Option<&ActiveAnimation> {
        self.animations.iter().chain(&self.retired_animations).find(|a| a.id == id)
    }

    /// Shows the effect of `id` on `target` from the next style update on.
    pub(crate) fn set_target(&mut self, id: u64, target: Option<NodeId>) {
        let of = |owner: NodeId| match target {
            Some(node) if node == owner => EffectTarget::Owner,
            Some(node) => EffectTarget::Element(node),
            None => EffectTarget::Nothing,
        };
        if let Some(a) = self.animations.iter_mut().chain(&mut self.retired_animations).find(|a| a.id == id) {
            a.effect_target = of(a.node);
        } else if let Some(t) = self.transitions.iter_mut().chain(&mut self.retired).find(|t| t.id == id) {
            t.effect_target = of(t.node);
        } else if let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) {
            a.untargeted = target.is_none();
            a.node = target.unwrap_or(a.node);
            a.tracks.clear();
            a.custom_tracks.clear();
        }
        self.last_sampled_ms = None;
    }

    /// The computed keyframes of a CSS transition, or a running CSS animation.
    pub(crate) fn css_keyframes(&self, id: u64, underlying: Option<&ComputedStyle>) -> Option<Keyframes> {
        if let Some(t) = self.transition(id) {
            if t.keyframes.is_some() {
                return None;
            }
            let frame = |offset: f32, style: &ComputedStyle| (Some(offset), vec![
                ("easing".to_owned(), "linear".to_owned()),
                ("composite".to_owned(), "auto".to_owned()),
                (idl_name(t.name()), value(style, t.name())),
            ]);
            return Some(vec![frame(0., &t.from), frame(1., &t.to)]);
        }
        let a = self.animations.iter().find(|a| a.id == id && a.kf_override.is_none())?;
        Some(computed_keyframes(&a.tracks, &a.frames, a.spec.timing, underlying))
    }

    /// The keyframes of the CSS animation `id` on `node`, an element of another document with the
    /// styles `styles`. Without a style there they stay as the rule writes them.
    pub(crate) fn foreign_keyframes(
        &self, id: u64, node: NodeId, styles: &Styles, dom: &Dom, engine: &StyleEngine,
        shadow_engines: &crate::shadow_engines::ShadowEngines, vp: ViewportCtx,
    ) -> Option<Keyframes> {
        let a = self.css_animation(id).filter(|a| a.kf_override.is_none())?;
        let rules = keyframes_engine(dom, a.node, &a.spec.name, engine, shadow_engines, || false);
        let Some(style) = a.target.styles(styles).get(&node) else {
            return Some(specified_keyframes(&rules.keyframes(&a.spec.name)?.keyframes, a.spec.timing));
        };
        let parent = if a.target == AnimTarget::Element { dom.parent(node) } else { Some(node) };
        let (tracks, _, rule) = tracks(dom, node, rules, &a.spec, style, parent.and_then(|n| styles.elements.get(&n)), vp)?;
        Some(computed_keyframes(&tracks, &rule, a.spec.timing, Some(style)))
    }

    /// Puts the transitions in composite order, once script made two of them set the same property.
    pub(super) fn order_transitions(&mut self) {
        if self.transitions.iter().any(|t| t.keyframes.is_some()) {
            self.transitions.sort_by(|a, b| (a.generation, a.name()).cmp(&(b.generation, b.name())));
        }
    }

    /// Gives `id` another effect, or none (`effect = null`), which ends it at once.
    pub(crate) fn replace_effect(
        &mut self, id: u64, effect: Option<ReplacementEffect>, dom: &Dom,
        base: &Styles, shown: &Styles, engine: &StyleEngine, vp: ViewportCtx,
    ) {
        let effect = effect.unwrap_or_else(|| ReplacementEffect {
            keyframes: Vec::new(), spec: default_web_spec(), composite: CompositeOp::Replace,
        });
        let base_of = |n: NodeId| base.elements.get(&n).or_else(|| shown.elements.get(&n));
        let build = |node: Option<NodeId>| node.and_then(|node| Some((node, base_of(node)?))).map(|(node, style)| {
            js_tracks(dom, node, engine, &effect.keyframes, style, dom.parent(node).and_then(base_of), vp)
        }).unwrap_or_default();
        self.unretire(id);
        if let Some(a) = self.animations.iter_mut().find(|a| a.id == id) {
            (a.tracks, a.custom_tracks) = build(a.shown_on());
            let name = std::mem::take(&mut a.spec.name);
            let play_state = a.spec.play_state;
            a.effect_easing = effect.spec.timing;
            a.spec = AnimationSpec { name, play_state, timing: a.spec.timing, ..effect.spec };
            a.spec_override = SpecFields::ALL;
            a.composite = effect.composite;
            a.kf_override = Some(effect.keyframes);
        } else if let Some(t) = self.transitions.iter_mut().find(|t| t.id == id) {
            t.duration = effect.spec.duration_ms;
            t.delay = effect.spec.delay_ms;
            t.timing = effect.spec.timing;
            t.keyframes = Some(TransitionKeyframes { tracks: Arc::new(build(t.shown_on()).0) });
            self.order_transitions();
        } else if let Some(a) = self.js_animations.iter_mut().find(|a| a.id == id) {
            (a.tracks, a.custom_tracks) = build((!a.untargeted).then_some(a.node));
            a.keyframes = effect.keyframes;
            a.spec = effect.spec;
            a.composite = effect.composite;
            a.finished = false;
        }
        self.last_sampled_ms = None;
    }
}

/// Computed keyframes as `getKeyframes()` lists them: each offset's easing, composite and
/// `(IDL name, value)` pairs.
pub(crate) type Keyframes = Vec<(Option<f32>, Vec<(String, String)>)>;

fn value(style: &ComputedStyle, name: &str) -> String {
    makepad_web_css::serialize_computed_property(style, None, None, Default::default(), name)
}

/// The keyframes of a `rule` that set `tracks`, easing with `timing` where they name no easing.
/// `underlying` gives the values of the implicit `from` and `to` keyframes.
fn computed_keyframes(tracks: &[Track], rule: &[Frame], timing: TimingFunction, underlying: Option<&ComputedStyle>) -> Keyframes {
    let words = |easing: TimingFunction, composite: &str| vec![
        ("easing".to_owned(), easing.css_text()), ("composite".to_owned(), composite.to_owned()),
    ];
    if tracks.is_empty() {
        return Vec::new();
    }
    // Rule keyframes that share offset, easing and composite are one (CSS Animations 2 §4.2).
    let mut frames: Vec<(Frame, Vec<(String, String)>)> = Vec::new();
    for &set in rule {
        let set = Frame { timing: Some(set.timing.unwrap_or(timing)), ..set };
        if !frames.iter().any(|(f, _)| *f == set) {
            frames.push((set, words(set.timing.unwrap_or(timing), set.composite.map_or("auto", composite_name))));
        }
    }
    for track in tracks {
        for stop in &track.stops {
            let set = Frame { offset: stop.offset, timing: Some(stop.timing.unwrap_or(timing)), composite: stop.composite };
            let Some((_, pairs)) = frames.iter_mut().find(|(f, _)| *f == set) else { continue };
            // The computed `transform` keeps its functions; only the resolved value is a matrix.
            let text = stop.functions.as_deref().and_then(|f| sampled_text(f, f, &stop.style.box_style.fx.transform))
                .unwrap_or_else(|| value(&stop.style, track.property.name()));
            pairs.push((idl_name(track.property.name()), text));
        }
    }
    // Properties an end of the rule leaves out come from the element's own style.
    for offset in [0., 1.] {
        let Some(style) = underlying else { break };
        let mut implicit = tracks.iter().filter(|t| !t.stops.iter().any(|s| s.offset == offset))
            .map(|t| (idl_name(t.property.name()), value(style, t.property.name()))).peekable();
        if implicit.peek().is_none() { continue; }
        let plain = Frame { offset, timing: Some(timing), composite: None };
        let at = frames.iter().position(|(f, _)| *f == plain).unwrap_or_else(|| {
            let at = frames.iter().take_while(|(f, _)| f.offset <= offset).count();
            frames.insert(at, (plain, words(timing, "replace")));
            at
        });
        frames[at].1.extend(implicit);
    }
    frames.into_iter().map(|(f, pairs)| (Some(f.offset), pairs)).collect()
}

fn declared_text(d: &Declaration) -> String { d.declaration_value_text().trim().to_owned() }

/// The keyframes of a rule as it writes them.
fn specified_keyframes(rule: &[makepad_web_css::Keyframe], timing: TimingFunction) -> Keyframes {
    rule.iter().flat_map(|k| {
        let text = |name: &str| k.declarations.iter().rev().find(|d| d.name == name).map(declared_text);
        let mut pairs = vec![
            ("easing".to_owned(), text("animation-timing-function").unwrap_or_else(|| timing.css_text())),
            ("composite".to_owned(), text("animation-composition").unwrap_or_else(|| "auto".to_owned())),
        ];
        pairs.extend(k.declarations.iter().filter(|d| !d.name.starts_with("animation-")).map(|d| (idl_name(&d.name), declared_text(d))));
        k.offsets.iter().map(move |&offset| (Some(offset), pairs.clone()))
    }).collect()
}

fn composite_name(op: CompositeOp) -> &'static str {
    match op {
        CompositeOp::Replace => "replace",
        CompositeOp::Add => "add",
        CompositeOp::Accumulate => "accumulate",
    }
}

/// The keyframe member naming a CSS property (Web Animations 1 §6.6).
fn idl_name(property: &str) -> String {
    match property {
        "float" => return "cssFloat".into(),
        "offset" => return "cssOffset".into(),
        _ if property.starts_with("--") => return property.into(),
        _ => {}
    }
    let mut out = String::with_capacity(property.len());
    let mut upper = false;
    for c in property.strip_prefix('-').unwrap_or(property).chars() {
        if c == '-' {
            upper = true;
        } else {
            out.push(if upper { c.to_ascii_uppercase() } else { c });
            upper = false;
        }
    }
    out
}

impl AnimationEngine {
    /// Export the resolved stop styles, including implicit endpoints. Composite
    /// operations requiring the underlying value every frame stay on the site.
    pub(crate) fn compositor_tracks(&self, host: &crate::js_host::WebHost) -> Vec<makepad_web_types::display_list::CompositorAnimTrack> {
        use makepad_web_css::AnimationDirection::*;
        use makepad_web_types::display_list::{CompositorAnimTrack, CompositorKeyframe};
        use makepad_web_paint::WindowPaintScratch;

        let curve = |timing| match timing {
            TimingFunction::Linear => Some([0., 0., 1., 1.]),
            TimingFunction::CubicBezier(a, b, c, d) => Some([a, b, c, d]),
            _ => None,
        };
        let mut result = Vec::new();
        let now = host.clock.anim_now();
        let mut offer = |node: NodeId, id, spec: &AnimationSpec, elapsed_ms: f64, playback_rate: f64,
                         effect, easing, tracks: &[Track], css| {
            let Some(easing) = curve(easing) else { return };
            let Some(effect) = curve(effect) else { return };
            let layout = crate::tree_build::layout_id(node);
            let Some(paint) = host.paint_tree.find(layout) else { return };
            if paint.fragment_count > 1 || playback_rate == 0. || !playback_rate.is_finite() || !elapsed_ms.is_finite() { return; }
            let Some(timeline) = crate::web_anim_engine::compositor_timeline(host, node, css) else { return };
            let iterations = match spec.iteration_count {
                AnimationIterationCount::Infinite => None,
                AnimationIterationCount::Finite(n) if n > 0. && n.is_finite() => Some(n),
                _ => return,
            };
            if !spec.duration_ms.is_finite() || spec.duration_ms <= 0. { return; }
            for track in tracks {
                let keyframes = || {
                    let mut keys = Vec::with_capacity(track.stops.len() + 2);
                    let value = |style| WindowPaintScratch::animation_value(paint, style, track.property);
                    let underlying = || value(host.base_styles.elements.get(&node)?);
                    if track.stops.first()?.offset > 0. {
                        keys.push(CompositorKeyframe { offset: 0., easing, value: underlying()? });
                    }
                    for stop in &track.stops {
                        if stop.composite.is_some_and(|op| op != CompositeOp::Replace) { return None; }
                        keys.push(CompositorKeyframe {
                            offset: stop.offset, value: value(&stop.style)?,
                            easing: match stop.timing { Some(t) => curve(t)?, None => easing },
                        });
                    }
                    if track.stops.last()?.offset < 1. {
                        keys.push(CompositorKeyframe { offset: 1., easing, value: underlying()? });
                    }
                    Some(keys)
                };
                let Some(keyframes) = keyframes() else { continue };
                result.push(CompositorAnimTrack {
                    id, node: layout.0, timeline, elapsed_ms, duration_ms: spec.duration_ms, playback_rate, iterations,
                    reverse: matches!(spec.direction, Reverse | AlternateReverse),
                    alternate: matches!(spec.direction, Alternate | AlternateReverse),
                    easing: effect, keyframes,
                });
            }
        };
        for a in &self.animations {
            if a.target != AnimTarget::Element || a.canceled || a.finished || a.paused_at.is_some()
                || a.composite != CompositeOp::Replace { continue; }
            if let Some(node) = a.shown_on() {
                offer(node, a.id, &a.spec, a.elapsed(now), a.playback_rate, a.effect_easing, a.keyframe_easing(), &a.tracks, true);
            }
        }
        for a in &self.js_animations {
            if a.canceled || a.finished || a.paused || a.untargeted || a.on_marker()
                || a.composite != CompositeOp::Replace || a.iteration_composite != CompositeOp::Replace { continue; }
            if let Some(time) = a.current_time(now) {
                offer(a.node, a.id, &a.spec, time - a.spec.delay_ms, a.playback_rate,
                    a.spec.timing, TimingFunction::Linear, &a.tracks, false);
            }
        }
        result
    }
}
