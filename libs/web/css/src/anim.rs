#![forbid(unsafe_code)]
//! CSS animation lists, easing and interpolation in computed-value space.
use crate::shorthand::{trim, Builder};
use crate::style::{canonical_property, shorthand_longhands};
use crate::values::{comp_function, comp_ident, split_commas, components, substitute_vars};
use crate::{BoxStyle, ComputedStyle, Declaration, PropId, Token, ViewportCtx};
use std::borrow::Cow;
use std::sync::Arc;
use PropId as P;

#[path = "anim_transform.rs"]
pub(crate) mod anim_transform;
#[path = "anim_range.rs"]
pub(crate) mod range;
#[path = "anim_linear.rs"]
pub(crate) mod linear;
pub use crate::anim_lerp::{animatable_props, interpolate_property, is_animatable, is_interpolable_pair, prop_differs};

pub const MAX_ANIM_LAYERS: usize = 64;
pub(crate) const TRANSITION: [P; 5] =
    [P::TransitionProperty, P::TransitionDuration, P::TransitionTimingFunction, P::TransitionDelay, P::TransitionBehavior];
pub(crate) const ANIMATION: [P; 11] = [
    P::AnimationName,
    P::AnimationDuration,
    P::AnimationTimingFunction,
    P::AnimationDelay,
    P::AnimationIterationCount,
    P::AnimationDirection,
    P::AnimationFillMode,
    P::AnimationPlayState,
    P::AnimationTimeline,
    P::AnimationRangeStart,
    P::AnimationRangeEnd,
];

const TRANSITION_INITIAL: [&str; 5] = ["all", "0s", "ease", "0s", "normal"];
const ANIMATION_INITIAL: [&str; 8] = ["none", "auto", "ease", "0s", "1", "normal", "none", "running"];
const RESET_ONLY: [&str; 3] = ["auto", "normal", "normal"];

macro_rules! keywords {
    ($name:ident,$initial:ident=$first:literal,$($variant:ident=$word:literal),*)=>{
        #[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
        pub enum $name { #[default] $initial,$($variant),* }
        impl $name {
            fn parse(v:&[Token])->Option<Self> {
                crate::shorthand::kw(v, &[($first, Self::$initial), $(($word, Self::$variant)),*])
            }
            fn css(self)->&'static str { match self {Self::$initial=>$first,$(Self::$variant=>$word),*} }
        }
    };
}
keywords!(
    AnimationDirection,
    Normal = "normal",
    Reverse = "reverse",
    Alternate = "alternate",
    AlternateReverse = "alternate-reverse"
);
keywords!(AnimationFillMode, None = "none", Forwards = "forwards", Backwards = "backwards", Both = "both");
keywords!(TransitionBehavior, Normal = "normal", AllowDiscrete = "allow-discrete");
keywords!(AnimationComposition, Replace = "replace", Add = "add", Accumulate = "accumulate");
keywords!(AnimationPlayState, Running = "running", Paused = "paused");
// `Start` is `jump-start` under its legacy spelling, which serializes as written.
keywords!(StepPosition, JumpEnd = "jump-end", JumpStart = "jump-start", JumpNone = "jump-none", JumpBoth = "jump-both", Start = "start");

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TimingFunction {
    Linear,
    Piecewise(usize),
    CubicBezier(f32, f32, f32, f32),
    Steps(u32, StepPosition),
}
const BEZIER_KEYWORDS: &[(&str, TimingFunction)] = &[
    ("ease", TimingFunction::CubicBezier(0.25, 0.1, 0.25, 1.)),
    ("ease-in", TimingFunction::CubicBezier(0.42, 0., 1., 1.)),
    ("ease-out", TimingFunction::CubicBezier(0., 0., 0.58, 1.)),
    ("ease-in-out", TimingFunction::CubicBezier(0.42, 0., 0.58, 1.)),
];

impl Default for TimingFunction {
    fn default() -> Self {
        BEZIER_KEYWORDS[0].1
    }
}
/// A computed easing value. The variable-length stops stay owned by the
/// style until a runtime animation or transition needs a copyable handle.
#[derive(Clone, Debug, PartialEq)]
pub enum Easing {
    Simple(TimingFunction),
    Piecewise(Arc<linear::Curve>),
}
impl Easing {
    fn resolve(&self) -> TimingFunction {
        match self {
            Self::Simple(tf) => *tf,
            Self::Piecewise(curve) => TimingFunction::Piecewise(curve.id()),
        }
    }

    fn css_text(&self) -> String {
        match self {
            Self::Simple(tf) => tf.css_text(),
            Self::Piecewise(curve) => curve.css_text(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionProp {
    All,
    None,
    Property(P),
    Shorthand(&'static [P]),
    Unsupported,
}
impl TransitionProp {
    pub fn matches(self, prop: P) -> bool {
        match self {
            Self::All => true,
            Self::None | Self::Unsupported => false,
            Self::Property(p) => p == prop,
            Self::Shorthand(list) => list.contains(&prop),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AnimationIterationCount {
    Finite(f32),
    Infinite,
}
impl Default for AnimationIterationCount {
    fn default() -> Self {
        Self::Finite(1.)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct TransitionSpec {
    pub property: TransitionProp,
    pub duration_ms: f64,
    pub timing: TimingFunction,
    pub delay_ms: f64,
}
#[derive(Clone, Debug, PartialEq)]
pub struct AnimationSpec {
    pub name: String,
    pub duration_ms: f64,
    pub timing: TimingFunction,
    pub delay_ms: f64,
    pub iteration_count: AnimationIterationCount,
    pub direction: AnimationDirection,
    pub fill_mode: AnimationFillMode,
    pub play_state: AnimationPlayState,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnimProps {
    pub transition_property: Vec<TransitionProp>,
    // Keep the CSSOM spelling of logical properties, shorthands and unknown identifiers.
    transition_names: Vec<(usize, String)>,
    pub transition_duration: Vec<f32>,
    pub transition_timing: Vec<Easing>,
    pub transition_delay: Vec<f32>,
    pub transition_behavior: Vec<TransitionBehavior>,
    pub animation_composition: Vec<AnimationComposition>,
    pub animation_name: Vec<Option<String>>,
    pub animation_duration: Vec<Option<f32>>,
    pub animation_timing: Vec<Easing>,
    pub animation_delay: Vec<f32>,
    pub animation_iteration_count: Vec<AnimationIterationCount>,
    pub animation_direction: Vec<AnimationDirection>,
    pub animation_fill_mode: Vec<AnimationFillMode>,
    pub animation_play_state: Vec<AnimationPlayState>,
}
fn layer_item<T>(values: &[T], i: usize) -> Option<&T> {
    values.get(i % values.len().max(1))
}

fn cycle<T: Copy + Default>(values: &[T], i: usize) -> T {
    layer_item(values, i).copied().unwrap_or_default()
}

// Convert in the tokenizer's precision before widening to the timeline clock.
pub(crate) fn milliseconds(seconds: f32) -> f64 {
    let ms = seconds * 1000.;
    if ms.is_finite() { f64::from(ms) } else { f64::from(seconds) * 1000. }
}
impl AnimProps {
    pub fn resolved_transitions(&self) -> Vec<TransitionSpec> {
        (0..self.transition_property.len().max(1))
            .map(|i| TransitionSpec {
                property: self.transition_property.get(i).copied().unwrap_or(TransitionProp::All),
                duration_ms: milliseconds(cycle(&self.transition_duration, i)),
                timing: layer_item(&self.transition_timing, i).map_or_else(Default::default, Easing::resolve),
                delay_ms: milliseconds(cycle(&self.transition_delay, i)),
            })
            .collect()
    }
    /// Transitions on custom properties: each `--name` in `transition-property` with its
    /// spec and whether `transition-behavior` allows discrete steps (CSS Transitions 2 §3).
    pub fn resolved_custom_transitions(&self) -> Vec<(String, TransitionSpec, bool)> {
        let specs = self.resolved_transitions();
        self.transition_names.iter().filter(|(_, n)| n.starts_with("--")).filter_map(|(i, n)| {
            let discrete = cycle(&self.transition_behavior, *i) == TransitionBehavior::AllowDiscrete;
            Some((n.clone(), specs.get(*i)?.clone(), discrete))
        }).collect()
    }
    pub fn resolved_animations(&self) -> Vec<AnimationSpec> {
        self.animation_name
            .iter()
            .enumerate()
            .filter_map(|(i, name)| name.as_ref().map(|name| (i, name)))
            .map(|(i, name)| AnimationSpec {
                name: name.clone(),
                duration_ms: milliseconds(cycle(&self.animation_duration, i).unwrap_or_default()),
                timing: layer_item(&self.animation_timing, i).map_or_else(Default::default, Easing::resolve),
                delay_ms: milliseconds(cycle(&self.animation_delay, i)),
                iteration_count: cycle(&self.animation_iteration_count, i),
                direction: cycle(&self.animation_direction, i),
                fill_mode: cycle(&self.animation_fill_mode, i),
                play_state: cycle(&self.animation_play_state, i),
            })
            .collect()
    }
}
fn number_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<f32> {
    let v = trim(v);
    match v {
        [Token::Number { value, .. }] if value.is_finite() => Some(*value),
        [Token::Function(_), ..] => crate::calc::parse_number(v, ctx),
        _ => None,
    }
}
pub(crate) fn time_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<f32> {
    let s = crate::calc::parse_time(v, ctx)?;
    let s = if s.is_nan() { 0.0 } else { s };
    Some(s.clamp(f32::MIN, f32::MAX))
}
pub(crate) fn duration_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<f32> {
    if crate::values::negative_literal(v) {
        return None;
    }
    time_ctx(v, ctx).map(|s| s.max(0.0))
}
fn iterations_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<AnimationIterationCount> {
    if comp_ident(v).is_some_and(|s| s.eq_ignore_ascii_case("infinite")) {
        Some(AnimationIterationCount::Infinite)
    } else if crate::values::negative_literal(v) {
        None
    } else {
        number_ctx(v, ctx).map(|n| AnimationIterationCount::Finite(if n.is_nan() { 0.0 } else { n.max(0.0) }))
    }
}
fn property(v: &[Token]) -> Option<TransitionProp> {
    let name = comp_ident(v)?.to_ascii_lowercase();
    match name.as_str() {
        "all" => Some(TransitionProp::All),
        "none" => Some(TransitionProp::None),
        "inherit" | "initial" | "revert" | "revert-layer" | "unset" | "default" => None,
        _ => {
            let canon = canonical_property(&name);
            Some(if let Some(p) = P::from_name(canon) {
                TransitionProp::Property(p)
            } else if let Some(list) = shorthand_longhands(canon) {
                TransitionProp::Shorthand(list)
            } else {
                TransitionProp::Unsupported
            })
        }
    }
}
fn name(v: &[Token]) -> Option<Option<String>> {
    if crate::shorthand::ident_in(v, &["none"]) { return Some(None); }
    Some(Some(crate::parser::keyframes_name(v)?.to_owned()))
}
/// CSSOM spelling of one `animation-name` entry.
fn name_css(name: &Option<String>) -> String {
    let Some(name) = name else { return "none".into() };
    if crate::parser::keyframes_name(&[Token::Ident(name.as_str().into())]).is_none() {
        format!("\"{name}\"")
    } else {
        crate::cssom::css_escape(name)
    }
}
fn animation_duration_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<Option<f32>> {
    if comp_ident(v).is_some_and(|s| s.eq_ignore_ascii_case("auto")) {
        return Some(None);
    }
    duration_ctx(v, ctx).map(Some)
}
fn named_easing(v: &[Token]) -> Option<TimingFunction> {
    use TimingFunction::*;
    match comp_ident(v)? {
        word if word.eq_ignore_ascii_case("linear") => Some(Linear),
        word if word.eq_ignore_ascii_case("step-start") => Some(Steps(1, StepPosition::Start)),
        word if word.eq_ignore_ascii_case("step-end") => Some(Steps(1, StepPosition::JumpEnd)),
        _ => crate::shorthand::kw(v, BEZIER_KEYWORDS),
    }
}

fn steps(args: &[&[Token]], ctx: &crate::LengthCtx) -> Option<(u32, StepPosition)> {
    let count = trim(args.first()?);
    if matches!(count, [Token::Number { value, .. }] if *value < 1.0) { return None; }
    let n = crate::calc::parse_integer(count, ctx)?;
    let pos = match args {
        [_] => StepPosition::JumpEnd,
        [_, p] if crate::shorthand::ident_in(trim(p), &["end"]) => StepPosition::JumpEnd,
        [_, p] => StepPosition::parse(trim(p))?,
        _ => return None,
    };
    let min_steps = if pos == StepPosition::JumpNone { 2 } else { 1 };
    if n < min_steps && (matches!(count, [Token::Number { .. }]) || number_ctx(count, ctx)?.is_nan()) {
        return None;
    }
    Some((n.max(min_steps) as u32, pos))
}

fn steps_css(count: impl std::fmt::Display, pos: StepPosition) -> String {
    if pos == StepPosition::JumpEnd { format!("steps({count})") } else { format!("steps({count}, {})", pos.css()) }
}

fn easing_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<Easing> {
    let Some((func, body)) = comp_function(v) else { return named_easing(v).map(Easing::Simple) };
    let args = split_commas(body);
    match (func.to_ascii_lowercase().as_str(), args.as_slice()) {
        ("linear", _) => Some(Easing::Piecewise(linear::parse(&args, ctx, None)?)),
        ("cubic-bezier", [a, b, c, d]) => {
            let x = |v: &[Token]| {
                let n = number_ctx(v, ctx)?;
                if matches!(trim(v), [Token::Function(_), ..]) {
                    Some(if n.is_nan() { 0. } else { n.clamp(0., 1.) })
                } else {
                    (0.0..=1.).contains(&n).then_some(n)
                }
            };
            let curve = TimingFunction::CubicBezier(x(a)?, number_ctx(b, ctx)?, x(c)?, number_ctx(d, ctx)?);
            Some(Easing::Simple(curve))
        }
        ("steps", _) => {
            let (n, position) = steps(&args, ctx)?;
            Some(Easing::Simple(TimingFunction::Steps(n, position)))
        }
        _ => None,
    }
}
pub(crate) fn easing(v: &[Token]) -> Option<Easing> {
    easing_ctx(v, &crate::LengthCtx::default())
}

pub fn parse_timing_function(v: &[Token]) -> Option<TimingFunction> {
    easing(trim(v)).map(linear::standalone)
}

fn specified_number(v: &[Token]) -> String {
    crate::calc_serialize::serialize_math_fn(v).unwrap_or_else(|| crate::tokenizer::serialize(v))
}

fn specified_easing(v: &[Token]) -> Option<String> {
    let Some((name, body)) = comp_function(v) else { return Some(named_easing(v)?.css_text()) };
    let args = split_commas(body);
    let ctx = crate::LengthCtx::default();
    match name.to_ascii_lowercase().as_str() {
        "linear" => {
            let mut stops = Vec::new();
            linear::parse(&args, &ctx, Some(&mut stops))?;
            Some(format!("linear({})", stops.join(", ")))
        }
        "cubic-bezier" => {
            let numbers = args.iter().map(|arg| specified_number(trim(arg))).collect::<Vec<_>>();
            Some(format!("cubic-bezier({})", numbers.join(", ")))
        }
        "steps" => {
            let (_, pos) = steps(&args, &ctx)?;
            Some(steps_css(specified_number(trim(args.first()?)), pos))
        }
        _ => None,
    }
}

pub(crate) fn specified_list(prop: &str, v: &[Token]) -> Option<String> {
    let items = list(v, |item| match prop {
        "animation-name" => name(item).map(|name| name_css(&name)),
        _ => specified_easing(item),
    })?;
    Some(items.join(", "))
}

pub fn keyframe_timing_function(decls: &[Declaration], base: &ComputedStyle) -> Option<TimingFunction> {
    decls.iter().rev()
        .filter(|d| !d.important && canonical_property(&d.name) == "animation-timing-function")
        .find_map(|d| {
            let v = substitute_vars(&d.value, &mut |k| base.custom_properties.get(k).cloned(), 0)?;
            parse_timing_function(&v)
        })
}

pub fn eval_timing(tf: TimingFunction, progress: f32, before_flag: bool) -> f32 {
    // An effect's easing can feed a keyframe easing progress outside [0, 1].
    let t = if progress.is_finite() { f64::from(progress) } else { 0. };
    match tf {
        TimingFunction::Linear => t as f32,
        TimingFunction::Piecewise(id) => linear::eval(id, t as f32, before_flag),
        TimingFunction::Steps(n, pos) => {
            let n = f64::from(n.max(1));
            let x = t * n;
            let mut step = x.floor();
            if matches!(pos, StepPosition::JumpBoth | StepPosition::JumpStart | StepPosition::Start) {
                step += 1.;
            }
            if before_flag && x.fract() == 0. {
                step -= 1.;
            }
            let jumps = match pos {
                StepPosition::JumpBoth => n + 1.,
                StepPosition::JumpNone => (n - 1.).max(1.),
                _ => n,
            };
            if t >= 0. { step = step.max(0.); }
            if t <= 1. { step = step.min(jumps); }
            (step / jumps) as f32
        }
        TimingFunction::CubicBezier(x1, y1, x2, y2) => {
            if t == 0. || t == 1. {
                return t as f32;
            }
            if t < 0. || t > 1. {
                let (base, x, y, next_x, next_y) = if t < 0. { (0., x1, y1, x2, y2) } else { (1., x2, y2, x1, y1) };
                let (x, y) = if x == base && y == base { (next_x, next_y) } else { (x, y) };
                if x == base { return base; }
                return base + (progress - base) * (y - base) / (x - base);
            }
            let curve = |u: f64, a: f32, b: f32| {
                let v = 1. - u;
                3. * v * v * u * f64::from(a) + 3. * v * u * u * f64::from(b) + u * u * u
            };
            let (mut lo, mut hi, mut u) = (0., 1., t);
            for i in 0..32 {
                let err = curve(u, x1, x2) - t;
                if err.abs() < 1e-8 {
                    break;
                }
                if err > 0. {
                    hi = u
                } else {
                    lo = u
                }
                let v = 1. - u;
                let slope = 3. * (v * v * f64::from(x1) + 2. * v * u * f64::from(x2 - x1) + u * u * f64::from(1. - x2));
                let next = u - err / slope;
                u = if i < 8 && slope > 1e-6 && next > lo && next < hi { next } else { (lo + hi) * 0.5 };
            }
            curve(u, y1, y2) as f32
        }
    }
}

fn list<T>(v: &[Token], parse: impl Fn(&[Token]) -> Option<T>) -> Option<Vec<T>> {
    let values = split_commas(v);
    if values.len() > MAX_ANIM_LAYERS {
        return None;
    }
    values.into_iter().map(|v| parse(trim(v))).collect()
}
impl Builder<'_> {
    fn apply_transition_properties(&mut self, value: &[Token]) {
        let parts = split_commas(value);
        if parts.len() > MAX_ANIM_LAYERS {
            return;
        }
        let mut properties = Vec::with_capacity(parts.len());
        let mut names = Vec::new();
        let single = parts.len() == 1;
        for (i, part) in parts.into_iter().enumerate() {
            let part = trim(part);
            let Some(mut prop) = property(part) else { return };
            if prop == TransitionProp::None && !single {
                return;
            }
            let Some(ident) = comp_ident(part) else { return };
            if crate::logical::is_logical(ident) {
                let name = ident.to_ascii_lowercase();
                prop = crate::logical::transition_target(&name, self.inherited.used_writing_space()).unwrap_or(prop);
                names.push((i, name));
            } else if matches!(prop, TransitionProp::Shorthand(_) | TransitionProp::Unsupported) {
                let spelling = if matches!(prop, TransitionProp::Shorthand(_)) {
                    canonical_property(&ident.to_ascii_lowercase()).to_owned()
                } else {
                    ident.to_owned()
                };
                names.push((i, spelling));
            }
            properties.push(prop);
        }
        let anim = Arc::make_mut(self.bx.anim.get_or_insert_with(Default::default));
        anim.transition_property = properties;
        anim.transition_names = names;
    }
}
macro_rules! properties {
    ($( $id:ident : $field:ident, $parser:expr, $format:expr, $default:literal; )*)=>{
        impl Builder<'_> {
            pub(crate) fn apply_anim_property(&mut self,id:P,v:&[Token]){
                let ctx = self.ctx;
                match id {P::TransitionProperty=>self.apply_transition_properties(v),$(
                    P::$id=>if let Some(values)=list(v, |toks| ($parser)(toks, &ctx)){Arc::make_mut(self.bx.anim.get_or_insert_with(Default::default)).$field=values;},
                )* _=>unreachable!()}
            }
            pub(crate) fn copy_anim(&mut self,id:P,src:&BoxStyle) {
                if self.bx.anim.is_none() && src.anim.is_none(){return}
                let dst=Arc::make_mut(self.bx.anim.get_or_insert_with(Default::default));
                match id {P::TransitionProperty=>{
                    dst.transition_property=src.anim.as_ref().map(|a|a.transition_property.clone()).unwrap_or_default();
                    dst.transition_names=src.anim.as_ref().map(|a|a.transition_names.clone()).unwrap_or_default();
                    for (i, name) in &dst.transition_names {
                        if let Some(prop) = crate::logical::transition_target(name, self.inherited.used_writing_space()) {
                            dst.transition_property[*i] = prop;
                        }
                    }
                },$(P::$id=>dst.$field=src.anim.as_ref().map(|a|a.$field.clone()).unwrap_or_default(),)* _=>unreachable!()}
            }
        }
        impl AnimProps {
            fn layer_value(&self, id: P, i: usize) -> Cow<'_, str> {
                match id {
                    P::TransitionProperty => Cow::Borrowed(self.prop_css(i)),
                    $(P::$id => {
                        layer_item(&self.$field, i).map($format).map(Cow::from)
                            .unwrap_or(Cow::Borrowed($default))
                    },)*
                    _ => unreachable!(),
                }
            }

            pub fn css_value(&self,id:P)->Option<String> {
                match id {P::TransitionProperty=>Some((0..self.transition_property.len().max(1))
                    .map(|i|self.prop_css(i)).collect::<Vec<_>>().join(", ")),
                $(P::$id=>Some(if self.$field.is_empty(){$default.into()}else{
                    self.$field.iter().map($format).collect::<Vec<_>>().join(", ")
                }),)* _=>None}
            }
        }
    }
}
impl TimingFunction {
    /// CSSOM spelling of the easing function.
    pub fn css_text(&self) -> String {
        match *self {
            Self::Linear => "linear".into(),
            Self::Piecewise(id) => linear::get(id).map(|curve| curve.css_text()).unwrap_or_else(|| "linear".into()),
            Self::CubicBezier(a, b, c, d) => BEZIER_KEYWORDS.iter().find(|(_, value)| value == self)
                .map_or_else(|| format!("cubic-bezier({a}, {b}, {c}, {d})"), |(name, _)| (*name).into()),
            Self::Steps(n, pos) => steps_css(n, pos),
        }
    }
}

fn count_css(count: &AnimationIterationCount) -> String {
    match count {
        AnimationIterationCount::Infinite => "infinite".into(),
        AnimationIterationCount::Finite(n) => n.to_string(),
    }
}
impl AnimProps {
    fn prop_css(&self, index: usize) -> &str {
        if let Ok(i) = self.transition_names.binary_search_by_key(&index, |(i, _)| *i) {
            return &self.transition_names[i].1;
        }
        match self.transition_property.get(index).copied().unwrap_or(TransitionProp::All) {
            TransitionProp::All => "all",
            TransitionProp::None => "none",
            TransitionProp::Property(id) => id.name(),
            TransitionProp::Shorthand(_) | TransitionProp::Unsupported => "none",
        }
    }
    /// The shortest serialization: components at their initial value are left out.
    pub fn shorthand_value(&self, key: &str) -> String {
        let transition = key == "transition";
        let count = if transition { self.transition_property.len() } else { self.animation_name.len() };
        (0..count.max(1)).map(|row| {
            if transition {
                layer_css(TRANSITION_INITIAL, |i| self.layer_value(TRANSITION[i], row))
            } else {
                let mut defaults = ANIMATION_INITIAL;
                defaults[1] = "0s";
                layer_css(defaults, |i| self.layer_value(ANIMATION[i], row))
            }
        }).collect::<Vec<_>>().join(", ")
    }
}

/// Transition properties come first. Animation names come last, after any conflicting keyword.
fn layer_css<'a, const N: usize>(defaults: [&str; N], value: impl Fn(usize) -> Cow<'a, str>) -> String {
    let values: [_; N] = std::array::from_fn(value);
    let animation = N == ANIMATION_INITIAL.len();
    let order: &[usize] = if animation { &[1, 2, 3, 4, 5, 6, 7, 0] } else { &[0, 1, 2, 3, 4] };
    let ambiguous = animation && values[0] != "none"
        && component_slot(&crate::tokenize(&values[0]), &[None; 8]).is_some();
    let mut out: Vec<&str> = Vec::new();
    for &i in order {
        if ambiguous || values[i] != defaults[i] || (i == 1 && values[3] != "0s") {
            out.push(values[i].as_ref());
        }
    }
    if out.is_empty() { defaults[0].into() } else { out.join(" ") }
}

/// Rebuild from specified longhands without computing times or resolving easing stops.
pub(crate) fn specified_shorthand(values: &[String]) -> String {
    let transition = values.len() == TRANSITION.len();
    if !transition && (values.len() != ANIMATION.len() || values[8..] != RESET_ONLY) {
        return String::new();
    }
    let tokens: Vec<_> = values.iter().take(8).map(|s| crate::tokenize(s)).collect();
    let columns: Vec<_> = tokens.iter().map(|t| split_commas(t)).collect();
    let count = columns[0].len();
    if columns.iter().any(|c| c.len() != count) { return String::new(); }
    (0..count).map(|row| {
        let value = |i: usize| {
            let item = trim(columns[i][row]);
            if i == 0 && !transition {
                if let Some(n) = name(item) { return Cow::Owned(name_css(&n)); }
            }
            if i != 0 {
                if let Some(word) = comp_ident(item) { return crate::values::lowercase(word); }
            }
            Cow::Owned(crate::tokenizer::serialize(item))
        };
        if transition { layer_css(TRANSITION_INITIAL, value) } else { layer_css(ANIMATION_INITIAL, value) }
    }).collect::<Vec<_>>().join(", ")
}

properties! {
    TransitionDuration:transition_duration,duration_ctx,|v|format!("{v}s"),"0s";
    TransitionTimingFunction:transition_timing,easing_ctx,Easing::css_text,"ease";
    TransitionDelay:transition_delay,time_ctx,|v|format!("{v}s"),"0s";
    TransitionBehavior:transition_behavior,|t, _| TransitionBehavior::parse(t),|v| v.css(),"normal";
    AnimationComposition:animation_composition,|t, _| AnimationComposition::parse(t),|v| v.css(),"replace";
    AnimationName:animation_name,|t, _| name(t),name_css,"none";
    AnimationDuration:animation_duration,animation_duration_ctx,|v|format!("{}s", v.unwrap_or_default()),"0s";
    AnimationTimingFunction:animation_timing,easing_ctx,Easing::css_text,"ease";
    AnimationDelay:animation_delay,time_ctx,|v|format!("{v}s"),"0s";
    AnimationIterationCount:animation_iteration_count,iterations_ctx,count_css,"1";
    AnimationDirection:animation_direction,|t, _| AnimationDirection::parse(t),|v| v.css(),"normal";
    AnimationFillMode:animation_fill_mode,|t, _| AnimationFillMode::parse(t),|v| v.css(),"none";
    AnimationPlayState:animation_play_state,|t, _| AnimationPlayState::parse(t),|v| v.css(),"running";
}

/// An animation name that also fits a free component is ambiguous until
/// that component has been filled. Resolve the same grammar in both directions.
fn component_slot(c: &[Token], slots: &[Option<&[Token]>]) -> Option<usize> {
    let animation = slots.len() == ANIMATION_INITIAL.len();
    let ctx = &crate::LengthCtx::default();
    (1..slots.len()).find(|&i| slots[i].is_none() && match (animation, i) {
        (true, 1) => crate::shorthand::ident_in(c, &["auto"]),
        (_, 2) => easing_ctx(c, ctx).is_some(),
        (false, 4) => TransitionBehavior::parse(c).is_some(),
        (true, 4) => iterations_ctx(c, ctx).is_some(),
        (true, 5) => AnimationDirection::parse(c).is_some(),
        (true, 6) => AnimationFillMode::parse(c).is_some(),
        (true, 7) => AnimationPlayState::parse(c).is_some(),
        _ => false,
    })
}

fn expand_layers<const N: usize>(
    v: &[Token],
    ids: &[P],
    defaults: [&str; N],
    out: &mut Vec<(P, Vec<Token>)>,
) -> bool {
    let layers = split_commas(v);
    if layers.len() > MAX_ANIM_LAYERS {
        return false;
    }
    let animation = N == ANIMATION_INITIAL.len();
    let mut columns: [Vec<Token>; N] = std::array::from_fn(|_| vec![]);
    for (i, layer) in layers.into_iter().enumerate() {
        let mut slots: [Option<&[Token]>; N] = [None; N];
        if trim(layer).is_empty() {
            return false;
        }
        for c in components(layer) {
            let time = time_ctx(c, &crate::LengthCtx::default()).is_some();
            let slot = if time && slots[1].is_none() {
                if crate::values::negative_literal(c) { return false; }
                1
            } else if time && slots[3].is_none() {
                3
            } else if let Some(slot) = component_slot(c, &slots) {
                slot
            } else if slots[0].is_none() && (if animation { name(c).is_some() } else { property(c).is_some() }) {
                0
            } else {
                return false;
            };
            slots[slot] = Some(c);
        }
        for j in 0..N {
            if i > 0 {
                columns[j].extend([Token::Comma, Token::Whitespace])
            }
            if let Some(tokens) = slots[j] {
                columns[j].extend_from_slice(tokens)
            } else {
                columns[j].extend(crate::tokenize(defaults[j]))
            }
        }
    }
    out.extend(ids.iter().copied().zip(columns));
    true
}
pub(crate) fn expand_transition(v: &[Token], out: &mut Vec<(P, Vec<Token>)>) -> bool {
    expand_layers(v, &TRANSITION, TRANSITION_INITIAL, out)
}
pub(crate) fn expand_animation(v: &[Token], out: &mut Vec<(P, Vec<Token>)>) -> bool {
    if !expand_layers(v, &ANIMATION, ANIMATION_INITIAL, out) {
        return false;
    }
    // Reset-only longhands take a single initial value regardless of the list length.
    for (id, value) in ANIMATION[8..].iter().zip(RESET_ONLY) {
        out.push((*id, crate::shorthand::ident_tok(value)));
    }
    true
}

pub(crate) fn compute_keyframe_style(
    initial: &ComputedStyle,
    base: &ComputedStyle,
    parent: Option<&ComputedStyle>,
    decls: &[Declaration],
    vp: ViewportCtx,
    registry: &crate::registered::Registry,
    font_units: &crate::font_units::FontUnitIndex,
    markers: &crate::counters::MarkerArena,
) -> (ComputedStyle, Vec<P>) {
    let sib = base.box_style.ext.as_ref().and_then(|e| e.sibling_info);
    let (cq_width, cq_height) = base.inherited.container_sizes();
    let _extras_guard = crate::values::UnitExtrasGuard::push(crate::values::UnitExtras {
        accent: base.inherited.accent_color,
        ahem: base.inherited.font_family.first().is_some_and(|f| f.eq_ignore_ascii_case("ahem")),
        root_ahem: base.inherited.root_font_ahem,
        root_line_height: Some(base.inherited.root_line_height),
        cq_width,
        cq_height,
        sibling_index: sib.map(|(i, _)| i),
        sibling_count: sib.map(|(_, c)| c),
        range_index: 0,
        random_element: Some(sib.map_or(1, |(i, c)| u64::from(i) << 32 | u64::from(c))),
        font_ratios: crate::font_units::for_style(font_units, &base.inherited),
        vertical: base.inherited.writing_mode().is_vertical(),
    });
    let mut b = Builder::from_base(base, parent.unwrap_or(initial), initial, vp);
    b.markers = Some(markers);
    let is_imp = |id: P| base.box_style.ext.as_ref().is_some_and(|e| e.is_important(id));
    let has_kf_custom = decls.iter().any(|d| !d.important && d.name.starts_with("--"));
    let resolve_custom = |b: &Builder<'_>| {
        let custom = base.custom_properties.clone();
        if !has_kf_custom { return (custom, Vec::new()); }
        // The keyframe's changes, the last per name winning, go over the base map at the end;
        // a keyframe that changes nothing keeps the base map's very `Arc`.
        let mut delta: Vec<(Arc<str>, Option<Arc<Vec<Token>>>)> = Vec::new();
        let current = |delta: &[(Arc<str>, Option<Arc<Vec<Token>>>)], k: &str| {
            match delta.iter().rev().find(|(n, _)| **n == *k) {
                Some((_, v)) => v.clone(),
                None => custom.get(k).cloned(),
            }
        };
        let mut anim_tainted: Vec<String> = b.inherited.ext.as_deref().map_or_else(Vec::new, |e| e.anim_taint.clone());
        for d in decls.iter().filter(|d| !d.important && d.name.starts_with("--")) {
            let name: Arc<str> = Arc::from(d.name.as_str());
            let v = if crate::values::contains_var(&d.value) {
                substitute_vars(&d.value, &mut |k| current(&delta, k), 0)
            } else {
                Some(d.value.clone())
            };
            match v {
                Some(toks) => {
                    let rule = registry.get(&d.name);
                    let initial = || rule.and_then(|r| r.initial.clone());
                    let inherited = || b.parent.custom_properties.get(&d.name).cloned().or_else(initial);
                    let value = match comp_ident(trim(&toks)).map(str::to_ascii_lowercase).as_deref() {
                        Some("revert" | "revert-layer" | "revert-rule") => {
                            delta.push((name, base.custom_properties.get(&d.name).cloned()));
                            continue;
                        }
                        Some("initial") => initial(),
                        Some("unset") if rule.is_some_and(|r| !r.inherits) => initial(),
                        Some("inherit" | "unset") => inherited(),
                        _ => if let Some(rule) = rule {
                            if !crate::registered::matches_syntax(&rule.syntax, &toks) { continue; }
                            Some(Arc::new(crate::values_fn::compute_registered_tokens(rule, &toks, &b.ctx,
                                crate::ColorCtx { current: b.inherited.color, dark_mode: b.dark_mode })))
                        } else { Some(Arc::new(toks)) },
                    };
                    delta.push((name, value));
                    if !anim_tainted.iter().any(|n| d.name == *n) { anim_tainted.push(d.name.to_string()); }
                }
                None => delta.push((name, None)),
            }
        }
        (crate::style::CustomProperties::with_delta(custom, delta), anim_tainted)
    };
    let writing_space = base.inherited.used_writing_space();
    let expand = |b: &Builder<'_>, custom: &crate::CustomProperties, longhands: &mut Vec<(P, Vec<Token>)>| {
        longhands.clear();
        for d in decls.iter().filter(|d| !d.important && !d.name.starts_with("--")) {
            let _scope = crate::random_fn::scope_for(&d.name, &d.value);
            if d.value.iter().any(|t| matches!(t, Token::Function(f) if ["random", "random-item", "var"].iter().any(|n| f.eq_ignore_ascii_case(n)))) {
                let env = crate::if_fn::IfEnv { viewport: vp, container: None, function_scope: None,
                    color: crate::ColorCtx { current: b.inherited.color, dark_mode: b.dark_mode }, registry,
                    parent_custom: &b.parent.custom_properties, parent_taint: &[], length_ctx: b.ctx };
                if let Some(v) = crate::attr::substitute_property_tokens(&d.value, custom, &Default::default(), env, &|_| None) {
                    crate::logical::expand_for_direction(&d.name, trim(&v), writing_space, longhands);
                }
            } else {
                crate::logical::expand_for_direction(&d.name, trim(&d.value), writing_space, longhands);
            }
        }
        // The element's own interpolate-size governs how its keyframes interpolate.
        longhands.retain(|(id, _)| !is_imp(*id) && *id != P::InterpolateSize);
    };
    let mut longhands = Vec::new();
    // Only var() references require a provisional map before the font and color are known.
    let reads_custom = has_kf_custom && decls.iter().any(|d| !d.important && !d.name.starts_with("--") && crate::values::contains_var(&d.value));
    let provisional = reads_custom.then(|| resolve_custom(&b));
    expand(&b, provisional.as_ref().map_or(&base.custom_properties, |(c, _)| c), &mut longhands);
    let apply_kf = |b: &mut Builder<'_>, id: P, v: &[Token]| {
        if matches!(
            comp_ident(trim(v)).map(str::to_ascii_lowercase).as_deref(),
            Some("revert" | "revert-layer" | "revert-rule")
        ) {
            // Reverting from the Animation origin restores the Author origin's base value.
            b.copy_from(id, base, false);
        } else {
            b.apply(id, v);
        }
    };
    for (id, v) in longhands.iter().filter(|(p, _)| *p == P::ColorScheme) {
        apply_kf(&mut b, *id, v);
    }
    let early = |p: P| matches!(p, P::FontSize | P::Color | P::ColorScheme);
    // As in the ordinary cascade, font-size reads the parent's em. All other
    // lengths, including registered values, read the keyframe's computed em.
    b.ctx.font_size = b.parent.inherited.font_size;
    b.ctx.root_font_size = b.parent.inherited.root_font_size;
    for (id, v) in longhands.iter().filter(|(p, _)| early(*p) && *p != P::ColorScheme) {
        apply_kf(&mut b, *id, v);
    }
    b.ctx.font_size = b.inherited.font_size;
    if parent.is_none() { b.ctx.root_font_size = b.ctx.font_size; }
    let refresh = reads_custom && !registry.is_empty() && (b.ctx.font_size != base.inherited.font_size
        || b.inherited.color != base.inherited.color || b.inherited.color_scheme != base.inherited.color_scheme);
    let (custom, anim_tainted) = provisional.filter(|_| !refresh).unwrap_or_else(|| resolve_custom(&b));
    if refresh {
        expand(&b, &custom, &mut longhands);
    }
    if !anim_tainted.is_empty() {
        crate::InheritedStyle::ext_mut(&mut b.inherited).anim_taint = anim_tainted;
    }
    for (id, v) in longhands.iter().filter(|(p, _)| !early(*p)) {
        apply_kf(&mut b, *id, v);
    }
    let mut props = Vec::new();
    for (id, _) in longhands {
        if (is_animatable(id) || crate::anim_text::discrete_font(id)) && !props.contains(&id) {
            props.push(id)
        }
    }
    (b.finish(custom, parent.is_none()), props)
}
