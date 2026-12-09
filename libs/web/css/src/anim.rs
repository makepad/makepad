#![forbid(unsafe_code)]
//! CSS animation lists, easing and interpolation in computed-value space.
use crate::shorthand::{expand, trim, Builder};
use crate::style::{canonical_property, shorthand_longhands};
use crate::values::{comp_function, comp_ident, split_commas, split_components, substitute_vars};
use crate::{BoxStyle, ComputedStyle, Declaration, PropId, Token, ViewportCtx};
use std::sync::Arc;
use PropId as P;

#[path = "anim_transform.rs"]
pub(crate) mod anim_transform;
pub use crate::anim_lerp::{animatable_props, interpolate_property, is_animatable, prop_differs};

pub const MAX_ANIM_LAYERS: usize = 64;
pub(crate) const TRANSITION: [P; 5] =
    [P::TransitionProperty, P::TransitionDuration, P::TransitionTimingFunction, P::TransitionDelay, P::TransitionBehavior];
pub(crate) const ANIMATION: [P; 8] = [
    P::AnimationName,
    P::AnimationDuration,
    P::AnimationTimingFunction,
    P::AnimationDelay,
    P::AnimationIterationCount,
    P::AnimationDirection,
    P::AnimationFillMode,
    P::AnimationPlayState,
];

macro_rules! keywords {
    ($name:ident,$initial:ident=$first:literal,$($variant:ident=$word:literal),*)=>{
        #[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
        pub enum $name { #[default] $initial,$($variant),* }
        impl $name {
            fn parse(v:&[Token])->Option<Self> {
                match comp_ident(v)?.to_ascii_lowercase().as_str() { $first=>Some(Self::$initial),$($word=>Some(Self::$variant),)* _=>None }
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
keywords!(StepPosition, JumpEnd = "jump-end", JumpStart = "jump-start", JumpNone = "jump-none", JumpBoth = "jump-both");

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TimingFunction {
    Linear,
    CubicBezier(f32, f32, f32, f32),
    Steps(u32, StepPosition),
}
impl Default for TimingFunction {
    fn default() -> Self {
        Self::CubicBezier(0.25, 0.1, 0.25, 1.)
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
    // Keep the CSSOM spelling of shorthands and unknown identifiers.
    transition_names: Vec<(usize, String)>,
    pub transition_duration: Vec<f32>,
    pub transition_timing: Vec<TimingFunction>,
    pub transition_delay: Vec<f32>,
    pub transition_behavior: Vec<TransitionBehavior>,
    pub animation_composition: Vec<AnimationComposition>,
    pub animation_name: Vec<String>,
    pub animation_duration: Vec<f32>,
    pub animation_timing: Vec<TimingFunction>,
    pub animation_delay: Vec<f32>,
    pub animation_iteration_count: Vec<AnimationIterationCount>,
    pub animation_direction: Vec<AnimationDirection>,
    pub animation_fill_mode: Vec<AnimationFillMode>,
    pub animation_play_state: Vec<AnimationPlayState>,
}
fn cycle<T: Copy>(v: &[T], i: usize, default: T) -> T {
    if v.is_empty() {
        default
    } else {
        v[i % v.len()]
    }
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
                property: cycle(&self.transition_property, i, TransitionProp::All),
                duration_ms: milliseconds(cycle(&self.transition_duration, i, 0.)),
                timing: cycle(&self.transition_timing, i, TimingFunction::default()),
                delay_ms: milliseconds(cycle(&self.transition_delay, i, 0.)),
            })
            .collect()
    }
    /// Transitions on custom properties: each `--name` in `transition-property` with its
    /// spec and whether `transition-behavior` allows discrete steps (CSS Transitions 2 §3).
    pub fn resolved_custom_transitions(&self) -> Vec<(String, TransitionSpec, bool)> {
        let specs = self.resolved_transitions();
        self.transition_names.iter().filter(|(_, n)| n.starts_with("--")).filter_map(|(i, n)| {
            let discrete = cycle(&self.transition_behavior, *i, Default::default()) == TransitionBehavior::AllowDiscrete;
            Some((n.clone(), specs.get(*i)?.clone(), discrete))
        }).collect()
    }
    pub fn resolved_animations(&self) -> Vec<AnimationSpec> {
        self.animation_name
            .iter()
            .enumerate()
            .filter(|(_, name)| name.as_str() != "none")
            .map(|(i, name)| AnimationSpec {
                name: name.clone(),
                duration_ms: milliseconds(cycle(&self.animation_duration, i, 0.)),
                timing: cycle(&self.animation_timing, i, TimingFunction::default()),
                delay_ms: milliseconds(cycle(&self.animation_delay, i, 0.)),
                iteration_count: cycle(&self.animation_iteration_count, i, Default::default()),
                direction: cycle(&self.animation_direction, i, Default::default()),
                fill_mode: cycle(&self.animation_fill_mode, i, Default::default()),
                play_state: cycle(&self.animation_play_state, i, Default::default()),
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
    if matches!(v, [Token::Dimension { value, .. }] if *value < 0.0) {
        return None;
    }
    time_ctx(v, ctx).map(|s| s.max(0.0))
}
fn iterations_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<AnimationIterationCount> {
    if comp_ident(v).is_some_and(|s| s.eq_ignore_ascii_case("infinite")) {
        Some(AnimationIterationCount::Infinite)
    } else if matches!(v, [Token::Number { value, .. }] if *value < 0.0) {
        None
    } else {
        number_ctx(v, ctx).map(|n| AnimationIterationCount::Finite(if n.is_nan() { 0.0 } else { n.max(0.0) }))
    }
}
fn time(v: &[Token]) -> Option<f32> { time_ctx(v, &crate::LengthCtx::default()) }
fn duration(v: &[Token]) -> Option<f32> { duration_ctx(v, &crate::LengthCtx::default()) }
fn iterations(v: &[Token]) -> Option<AnimationIterationCount> { iterations_ctx(v, &crate::LengthCtx::default()) }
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
fn name(v: &[Token]) -> Option<String> {
    match v {
        [Token::Ident(s)]
            if !["inherit", "initial", "revert", "revert-layer", "unset", "default"]
                .iter()
                .any(|w| s.eq_ignore_ascii_case(w)) =>
        {
            Some(if s.eq_ignore_ascii_case("none") { "none".into() } else { s.clone() })
        }
        [Token::String(s)] => Some(s.clone()),
        _ => None,
    }
}
fn easing_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<TimingFunction> {
    use TimingFunction::*;
    if let Some(word) = comp_ident(v) {
        return Some(match word.to_ascii_lowercase().as_str() {
            "linear" => Linear,
            "ease" => Default::default(),
            "ease-in" => CubicBezier(0.42, 0., 1., 1.),
            "ease-out" => CubicBezier(0., 0., 0.58, 1.),
            "ease-in-out" => CubicBezier(0.42, 0., 0.58, 1.),
            "step-start" => Steps(1, StepPosition::JumpStart),
            "step-end" => Steps(1, StepPosition::JumpEnd),
            _ => return None,
        });
    }
    let (func, body) = comp_function(v)?;
    let args = split_commas(body);
    match (func.to_ascii_lowercase().as_str(), args.as_slice()) {
        ("cubic-bezier", [a, b, c, d]) => {
            let (x1, y1, x2, y2) = (number_ctx(a, ctx)?, number_ctx(b, ctx)?, number_ctx(c, ctx)?, number_ctx(d, ctx)?);
            ((0.0..=1.).contains(&x1) && (0.0..=1.).contains(&x2)).then_some(CubicBezier(x1, y1, x2, y2))
        }
        ("steps", [count, ..]) if args.len() <= 2 => {
            let count = trim(count);
            if matches!(count, [Token::Number { value, .. }] if *value < 1.0) {
                return None;
            }
            let n = crate::calc::parse_integer(count, ctx)?;
            let pos = if let Some(p) = args.get(1) {
                let p = trim(p);
                match comp_ident(p)?.to_ascii_lowercase().as_str() {
                    "start" => StepPosition::JumpStart,
                    "end" => StepPosition::JumpEnd,
                    _ => StepPosition::parse(p)?,
                }
            } else {
                StepPosition::JumpEnd
            };
            let min_steps = if pos == StepPosition::JumpNone { 2 } else { 1 };
            if matches!(count, [Token::Number { .. }]) && n < min_steps {
                return None;
            }
            Some(Steps(n.max(min_steps) as u32, pos))
        }
        _ => None,
    }
}
pub(crate) fn easing(v: &[Token]) -> Option<TimingFunction> { easing_ctx(v, &crate::LengthCtx::default()) }

pub fn parse_timing_function(v: &[Token]) -> Option<TimingFunction> {
    easing(trim(v))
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
    let t = if progress.is_finite() { f64::from(progress.clamp(0., 1.)) } else { 0. };
    match tf {
        TimingFunction::Linear => t as f32,
        TimingFunction::Steps(n, pos) => {
            let n = f64::from(n.max(1));
            let x = t * n;
            let mut step = x.floor();
            if matches!(pos, StepPosition::JumpBoth | StepPosition::JumpStart) {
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
            (step.clamp(0., jumps) / jumps) as f32
        }
        TimingFunction::CubicBezier(x1, y1, x2, y2) => {
            if t == 0. || t == 1. {
                return t as f32;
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
        for (i, part) in parts.into_iter().enumerate() {
            let part = trim(part);
            let Some(prop) = property(part) else { return };
            if matches!(prop, TransitionProp::Shorthand(_) | TransitionProp::Unsupported) {
                let ident = comp_ident(part).unwrap();
                let spelling = if matches!(prop, TransitionProp::Shorthand(_)) {
                    canonical_property(&ident.to_ascii_lowercase()).to_owned()
                } else {
                    ident.to_owned()
                };
                names.push((i, spelling));
            }
            properties.push(prop);
        }
        let anim = self.bx.anim.get_or_insert_with(Default::default);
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
                    P::$id=>if let Some(values)=list(v, |toks| ($parser)(toks, &ctx)){self.bx.anim.get_or_insert_with(Default::default).$field=values;},
                )* _=>unreachable!()}
            }
            pub(crate) fn copy_anim(&mut self,id:P,src:&BoxStyle) {
                if self.bx.anim.is_none() && src.anim.is_none(){return}
                let dst=self.bx.anim.get_or_insert_with(Default::default);
                match id {P::TransitionProperty=>{
                    dst.transition_property=src.anim.as_ref().map(|a|a.transition_property.clone()).unwrap_or_default();
                    dst.transition_names=src.anim.as_ref().map(|a|a.transition_names.clone()).unwrap_or_default();
                },$(P::$id=>dst.$field=src.anim.as_ref().map(|a|a.$field.clone()).unwrap_or_default(),)* _=>unreachable!()}
            }
        }
        impl AnimProps {
            pub fn css_value(&self,id:P)->Option<String> {
                match id {P::TransitionProperty=>Some((0..self.transition_property.len().max(1))
                    .map(|i|self.prop_css(i)).collect::<Vec<_>>().join(", ")),
                $(P::$id=>Some(if self.$field.is_empty(){$default.into()}else{
                    self.$field.iter().map($format).collect::<Vec<String>>().join(", ")
                }),)* _=>None}
            }
        }
    }
}
fn timing_css(tf: &TimingFunction) -> String {
    use TimingFunction::*;
    for (value, name) in [
        (TimingFunction::default(), "ease"),
        (CubicBezier(0.42, 0., 1., 1.), "ease-in"),
        (CubicBezier(0., 0., 0.58, 1.), "ease-out"),
        (CubicBezier(0.42, 0., 0.58, 1.), "ease-in-out"),
    ] {
        if *tf == value {
            return name.into();
        }
    }
    match *tf {
        Linear => "linear".into(),
        CubicBezier(a, b, c, d) => format!("cubic-bezier({a}, {b}, {c}, {d})"),
        Steps(n, p) => format!("steps({n}, {})", p.css()),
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
        match self.transition_property.get(index).copied().unwrap_or(TransitionProp::All) {
            TransitionProp::All => "all",
            TransitionProp::None => "none",
            TransitionProp::Property(id) => id.name(),
            TransitionProp::Shorthand(_) | TransitionProp::Unsupported => {
                self.transition_names.binary_search_by_key(&index, |(i, _)| *i)
                    .map_or("none", |i| self.transition_names[i].1.as_str())
            }
        }
    }
    pub fn shorthand_value(&self, key: &str) -> String {
        if key == "transition" {
            return self
                .resolved_transitions()
                .into_iter()
                .enumerate()
                .map(|(i, t)| {
                    format!(
                        "{} {}s {} {}s{}",
                        self.prop_css(i),
                        t.duration_ms / 1000.,
                        timing_css(&t.timing),
                        t.delay_ms / 1000.,
                        if cycle(&self.transition_behavior, i, Default::default()) == TransitionBehavior::AllowDiscrete { " allow-discrete" } else { "" }
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
        }
        (0..self.animation_name.len().max(1))
            .map(|i| {
                let name = self.animation_name.get(i).map_or("none", String::as_str);
                format!(
                    "{}s {} {}s {} {} {} {} {}",
                    cycle(&self.animation_duration, i, 0.),
                    timing_css(&cycle(&self.animation_timing, i, Default::default())),
                    cycle(&self.animation_delay, i, 0.),
                    count_css(&cycle(&self.animation_iteration_count, i, Default::default())),
                    cycle(&self.animation_direction, i, Default::default()).css(),
                    cycle(&self.animation_fill_mode, i, Default::default()).css(),
                    cycle(&self.animation_play_state, i, Default::default()).css(),
                    name
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}
properties! {
    TransitionDuration:transition_duration,duration_ctx,|v|format!("{v}s"),"0s";
    TransitionTimingFunction:transition_timing,easing_ctx,timing_css,"ease";
    TransitionDelay:transition_delay,time_ctx,|v|format!("{v}s"),"0s";
    TransitionBehavior:transition_behavior,|t, _| TransitionBehavior::parse(t),|v|v.css().into(),"normal";
    AnimationComposition:animation_composition,|t, _| AnimationComposition::parse(t),|v|v.css().into(),"replace";
    AnimationName:animation_name,|t, _| name(t),Clone::clone,"none";
    AnimationDuration:animation_duration,duration_ctx,|v|format!("{v}s"),"0s";
    AnimationTimingFunction:animation_timing,easing_ctx,timing_css,"ease";
    AnimationDelay:animation_delay,time_ctx,|v|format!("{v}s"),"0s";
    AnimationIterationCount:animation_iteration_count,iterations_ctx,count_css,"1";
    AnimationDirection:animation_direction,|t, _| AnimationDirection::parse(t),|v|v.css().into(),"normal";
    AnimationFillMode:animation_fill_mode,|t, _| AnimationFillMode::parse(t),|v|v.css().into(),"none";
    AnimationPlayState:animation_play_state,|t, _| AnimationPlayState::parse(t),|v|v.css().into(),"running";
}

fn expand_layers<const N: usize>(
    v: &[Token],
    ids: &[P; N],
    defaults: [&str; N],
    out: &mut Vec<(P, Vec<Token>)>,
) -> bool {
    let layers = split_commas(v);
    if layers.len() > MAX_ANIM_LAYERS {
        return false;
    }
    let mut columns: [Vec<Token>; N] = std::array::from_fn(|_| vec![]);
    for (i, layer) in layers.into_iter().enumerate() {
        let mut slots: [Option<&[Token]>; N] = [None; N];
        if trim(layer).is_empty() {
            return false;
        }
        for c in split_components(layer) {
            let slot = if time(c).is_some() && slots[1].is_none() {
                if duration(c).is_none() {
                    return false;
                }
                1
            } else if time(c).is_some() && slots[3].is_none() {
                3
            } else if slots[2].is_none() && easing(c).is_some() {
                2
            } else if N == 5 && slots[4].is_none() && TransitionBehavior::parse(c).is_some() {
                4
            } else if N == 8 && slots[4].is_none() && iterations(c).is_some() {
                4
            } else if N == 8 && slots[5].is_none() && AnimationDirection::parse(c).is_some() {
                5
            } else if N == 8 && slots[6].is_none() && AnimationFillMode::parse(c).is_some() {
                6
            } else if N == 8 && slots[7].is_none() && AnimationPlayState::parse(c).is_some() {
                7
            } else if slots[0].is_none() && (if N == 8 { name(c).is_some() } else { property(c).is_some() }) {
                0
            } else {
                return false;
            };
            slots[slot] = Some(c);
        }
        for j in 0..N {
            if i > 0 {
                columns[j].push(Token::Comma)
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
    expand_layers(v, &TRANSITION, ["all", "0s", "ease", "0s", "normal"], out)
}
pub(crate) fn expand_animation(v: &[Token], out: &mut Vec<(P, Vec<Token>)>) -> bool {
    expand_layers(v, &ANIMATION, ["none", "0s", "ease", "0s", "1", "normal", "none", "running"], out)
}

pub(crate) fn compute_keyframe_style(
    initial: &ComputedStyle,
    base: &ComputedStyle,
    parent: Option<&ComputedStyle>,
    decls: &[Declaration],
    vp: ViewportCtx,
    registry: &crate::registered::Registry,
    font_units: &crate::font_units::FontUnitIndex,
) -> (ComputedStyle, Vec<P>) {
    let sib = base.box_style.ext.as_ref().and_then(|e| e.sibling_info);
    let _extras_guard = crate::values::UnitExtrasGuard::push(crate::values::UnitExtras {
        ahem: base.inherited.font_family.first().is_some_and(|f| f.eq_ignore_ascii_case("ahem")),
        root_ahem: base.inherited.root_font_ahem,
        root_line_height: Some(base.inherited.root_line_height),
        cq_width: None,
        cq_height: None,
        sibling_index: sib.map(|(i, _)| i),
        sibling_count: sib.map(|(_, c)| c),
        random_element: Some(sib.map_or(1, |(i, c)| u64::from(i) << 32 | u64::from(c))),
        font_ratios: crate::font_units::for_style(font_units, &base.inherited),
        vertical: base.inherited.writing_mode().is_vertical(),
    });
    let mut b = Builder::from_base(base, parent.unwrap_or(initial), initial, vp);
    let is_imp = |id: P| base.box_style.ext.as_ref().is_some_and(|e| e.is_important(id));
    let mut custom = base.custom_properties.clone();
    let has_kf_custom = decls.iter().any(|d| !d.important && d.name.starts_with("--"));
    if has_kf_custom {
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
            if matches!(
                comp_ident(trim(&d.value)).map(str::to_ascii_lowercase).as_deref(),
                Some("revert" | "revert-layer" | "revert-rule")
            ) {
                delta.push((name, base.custom_properties.get(&d.name).cloned()));
                continue;
            }
            let v = if crate::values::contains_var(&d.value) {
                substitute_vars(&d.value, &mut |k| current(&delta, k), 0)
            } else {
                Some(d.value.clone())
            };
            match v {
                Some(toks) => {
                    if let Some(rule) = registry.get(&d.name) {
                        if crate::registered::matches_syntax(&rule.syntax, &toks) {
                            let computed = crate::values_fn::compute_registered_tokens(rule, &toks, &b.ctx, b.dark_mode);
                            delta.push((name, Some(Arc::new(computed))));
                            if !anim_tainted.iter().any(|n| n == &d.name) { anim_tainted.push(d.name.clone()); }
                        }
                    } else {
                        delta.push((name, Some(Arc::new(toks))));
                        if !anim_tainted.iter().any(|n| n == &d.name) { anim_tainted.push(d.name.clone()); }
                    }
                }
                None => delta.push((name, None)),
            }
        }
        custom = crate::style::CustomProperties::with_delta(custom, delta);
        if !anim_tainted.is_empty() {
            let mut e = b.inherited.ext.as_deref().cloned().unwrap_or_default();
            e.anim_taint = anim_tainted;
            Arc::make_mut(&mut b.inherited).ext = Some(Arc::new(e));
        }
    }
    let mut longhands = Vec::new();
    for d in decls.iter().filter(|d| !d.important && !d.name.starts_with("--")) {
        let _scope = crate::random_fn::scope_for(&d.name, &d.value);
        if d.value.iter().any(|t| matches!(t, Token::Function(f) if ["random", "random-item", "var"].iter().any(|n| f.eq_ignore_ascii_case(n)))) {
            let env = crate::if_fn::IfEnv { viewport: vp, color_dark_mode: b.dark_mode, registry,
                parent_custom: &parent.unwrap_or(initial).custom_properties, parent_taint: &[], length_ctx: b.ctx };
            if let Some(v) = crate::attr::substitute_property_tokens(&d.value, &custom, &Default::default(), env, &|_| None) {
                expand(&d.name, trim(&v), &mut longhands);
            }
        } else {
            expand(&d.name, trim(&d.value), &mut longhands);
        }
    }
    // `interpolate-size` is not animatable, so a keyframe cannot change it: the
    // element's own value governs how its keyframes interpolate.
    longhands.retain(|(id, _)| !is_imp(*id) && *id != P::InterpolateSize);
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
    for (id, v) in longhands.iter().filter(|(p, _)| early(*p) && *p != P::ColorScheme) {
        apply_kf(&mut b, *id, v);
    }
    b.ctx.font_size = b.inherited.font_size;
    for (id, v) in longhands.iter().filter(|(p, _)| !early(*p)) {
        apply_kf(&mut b, *id, v);
    }
    let mut props = Vec::new();
    for (id, _) in longhands {
        if is_animatable(id) && !props.contains(&id) {
            props.push(id)
        }
    }
    (b.finish(custom, parent.is_none()), props)
}
