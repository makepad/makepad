#![forbid(unsafe_code)]
//! CSS animation lists, easing and interpolation in computed-value space.
use crate::shorthand::{expand, trim, Builder};
use crate::style::{canonical_property, shorthand_longhands};
use crate::values::{comp_function, comp_ident, split_commas, split_components, substitute_vars};
use crate::{
    BoxShadow, BoxStyle, CalcNode, ComputedStyle, Declaration, LengthOrAuto, LengthPercentage, PropId, Token,
    TransformOrigin, ViewportCtx, Visibility,
};
use makepad_web_types::Color;
use std::sync::Arc;
use PropId as P;

#[path = "anim_transform.rs"]
mod anim_transform;
use anim_transform::transform;
use anim_transform as xf;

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
fn milliseconds(seconds: f32) -> f64 {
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
fn time_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<f32> {
    let s = crate::calc::parse_time(v, ctx)?;
    let s = if s.is_nan() { 0.0 } else { s };
    Some(s.clamp(f32::MIN, f32::MAX))
}
fn duration_ctx(v: &[Token], ctx: &crate::LengthCtx) -> Option<f32> {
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
fn easing(v: &[Token]) -> Option<TimingFunction> { easing_ctx(v, &crate::LengthCtx::default()) }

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
        vertical: base.inherited.writing_mode().is_vertical(),
    });
    let mut b = Builder::from_base(base, parent.unwrap_or(initial), initial, vp);
    let is_imp = |id: P| base.box_style.ext.as_ref().is_some_and(|e| e.is_important(id));
    let mut custom = base.custom_properties.clone();
    let has_kf_custom = decls.iter().any(|d| !d.important && d.name.starts_with("--"));
    if has_kf_custom {
        let map = Arc::make_mut(&mut custom);
        let mut anim_tainted: Vec<String> = b.inherited.ext.as_deref().map_or_else(Vec::new, |e| e.anim_taint.clone());
        for d in decls.iter().filter(|d| !d.important && d.name.starts_with("--")) {
            if matches!(
                comp_ident(trim(&d.value)).map(str::to_ascii_lowercase).as_deref(),
                Some("revert" | "revert-layer" | "revert-rule")
            ) {
                match base.custom_properties.get(&d.name) {
                    Some(v) => { map.insert(d.name.clone(), v.clone()); }
                    None => { map.remove(&d.name); }
                }
                continue;
            }
            let v = if crate::values::contains_var(&d.value) {
                substitute_vars(&d.value, &mut |k| map.get(k).cloned(), 0)
            } else {
                Some(d.value.clone())
            };
            match v {
                Some(toks) => {
                    if let Some(rule) = registry.get(&d.name) {
                        if crate::registered::matches_syntax(&rule.syntax, &toks) {
                            let computed = crate::values_fn::compute_registered_tokens(rule, &toks, &b.ctx, b.dark_mode);
                            map.insert(d.name.clone(), Arc::new(computed));
                            if !anim_tainted.iter().any(|n| n == &d.name) { anim_tainted.push(d.name.clone()); }
                        }
                    } else {
                        map.insert(d.name.clone(), Arc::new(toks));
                        if !anim_tainted.iter().any(|n| n == &d.name) { anim_tainted.push(d.name.clone()); }
                    }
                }
                None => { map.remove(&d.name); }
            }
        }
        if !anim_tainted.is_empty() {
            let mut e = b.inherited.ext.as_deref().cloned().unwrap_or_default();
            e.anim_taint = anim_tainted;
            Arc::make_mut(&mut b.inherited).ext = Some(Arc::new(e));
        }
    }
    let mut longhands = Vec::new();
    for d in decls.iter().filter(|d| !d.important && !d.name.starts_with("--")) {
        if let Some(v) = substitute_vars(&d.value, &mut |k| custom.get(k).cloned(), 0) {
            expand(&d.name, trim(&v), &mut longhands);
        }
    }
    longhands.retain(|(id, _)| !is_imp(*id));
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

fn lerp(a: f32, b: f32, p: f32) -> f32 {
    (f64::from(a) + (f64::from(b) - f64::from(a)) * f64::from(p)) as f32
}
fn positive(a: f32, b: f32, p: f32) -> f32 {
    lerp(a, b, p).max(0.)
}
fn opacity(a: f32, b: f32, p: f32) -> f32 {
    lerp(a, b, p).clamp(0., 1.)
}
fn discrete<T: Clone>(a: &T, b: &T, p: f32) -> T {
    if p < 0.5 {
        a.clone()
    } else {
        b.clone()
    }
}
fn color(a: Color, b: Color, p: f32) -> Color {
    let alpha = lerp(a.a as f32, b.a as f32, p).clamp(0., 255.);
    if alpha <= 0. {
        return Color::TRANSPARENT;
    }
    let ch = |x: u8, y: u8| {
        (lerp(f32::from(x) * f32::from(a.a), f32::from(y) * f32::from(b.a), p) / alpha).clamp(0., 255.).round() as u8
    };
    Color::rgba(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b), alpha.round() as u8)
}
fn calc(v: &LengthPercentage) -> CalcNode {
    match v {
        LengthPercentage::Px(px) => CalcNode::Value { px: *px, percent: 0. },
        LengthPercentage::Percent(percent) => CalcNode::Value { px: 0., percent: *percent },
        LengthPercentage::Calc(c) => (**c).clone(),
    }
}
fn length(a: &LengthPercentage, b: &LengthPercentage, p: f32, nonnegative: bool) -> LengthPercentage {
    use LengthPercentage::*;
    let clamp = |v: f32| if nonnegative { v.max(0.) } else { v };
    match (a, b) {
        (Px(a), Px(b)) => Px(clamp(lerp(*a, *b, p))),
        (Percent(a), Percent(b)) => Percent(clamp(lerp(*a, *b, p))),
        _ => {
            let sum = match (calc(a), calc(b)) {
                (CalcNode::Value {px: x, percent: u}, CalcNode::Value {px: y, percent: v}) => {
                    let (px, percent) = (lerp(x, y, p), lerp(u, v, p));
                    let value = CalcNode::Value { px, percent };
                    // A nonnegative percentage base cannot make this sum negative.
                    if !nonnegative || (px >= 0. && percent >= 0.) {
                        return Calc(Arc::new(value));
                    }
                    value
                }
                (a, b) => CalcNode::Sum(vec![CalcNode::Scale(Box::new(a), 1. - p), CalcNode::Scale(Box::new(b), p)]),
            };
            Calc(Arc::new(if nonnegative {
                CalcNode::Max(vec![CalcNode::Value { px: 0., percent: 0. }, sum])
            } else {
                sum
            }))
        }
    }
}
fn size(a: &LengthOrAuto, b: &LengthOrAuto, p: f32, nonnegative: bool) -> LengthOrAuto {
    match (a, b) {
        (LengthOrAuto::Length(x), LengthOrAuto::Length(y)) => LengthOrAuto::Length(length(x, y, p, nonnegative)),
        _ => discrete(a, b, p),
    }
}
fn shadows(a: &[BoxShadow], b: &[BoxShadow], p: f32) -> Vec<BoxShadow> {
    let empty =
        |inset| BoxShadow { offset_x: 0., offset_y: 0., blur: 0., spread: 0., color: Color::TRANSPARENT, inset };
    let mut out = Vec::new();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or_else(|| empty(b[i].inset));
        let y = b.get(i).copied().unwrap_or_else(|| empty(a[i].inset));
        if x.inset != y.inset {
            return if p < 0.5 { a.to_vec() } else { b.to_vec() };
        }
        out.push(BoxShadow {
            offset_x: lerp(x.offset_x, y.offset_x, p),
            offset_y: lerp(x.offset_y, y.offset_y, p),
            blur: positive(x.blur, y.blur, p),
            spread: lerp(x.spread, y.spread, p),
            color: color(x.color, y.color, p),
            inset: x.inset,
        });
    }
    out
}
fn visibility(a: Visibility, b: Visibility, p: f32) -> Visibility {
    if p <= 0. {
        a
    } else if p >= 1. {
        b
    } else if a == Visibility::Visible || b == Visibility::Visible {
        Visibility::Visible
    } else {
        discrete(&a, &b, p)
    }
}
fn line_height(a: crate::LineHeight, b: crate::LineHeight, p: f32) -> crate::LineHeight {
    use crate::LineHeight::*;
    match (a, b) {
        (Px(a), Px(b)) => Px(positive(a, b, p)),
        (Number(a), Number(b)) => Number(positive(a, b, p)),
        _ => discrete(&a, &b, p),
    }
}

// The dispatch table is shared by change detection and sampling, so both operate on exactly one longhand.

macro_rules! put {
    ($out:ident, inherited, [$($f:tt)*], $v:expr) => {Arc::make_mut(&mut $out.inherited).$($f)* = $v};
    ($out:ident, box_style, [$($f:tt)*], $v:expr) => {$out.box_style.$($f)* = $v};
}
fn mix<T>(a: &T, b: &T, p: f32, f: fn(&T, &T, f32) -> T) -> T {
    f(a, b, p)
}
macro_rules! animatable {
    ($($id:ident: $group:ident [$($f:tt)*] => $mix:expr;)*) => {
        pub fn animatable_props()->&'static [P] { &[$(P::$id,)* P::TextDecorationColor] }
        pub fn is_animatable(p:P)->bool {matches!(p,$(P::$id|)* P::TextDecorationColor)}
        pub fn prop_differs(p:P,a:&ComputedStyle,b:&ComputedStyle)->bool {
            match p {$(P::$id=>a.$group.$($f)* != b.$group.$($f)*,)*
                P::TextDecorationColor=>decoration(a)!=decoration(b),_=>false}
        }
        pub fn interpolate_property(id:P,a:&ComputedStyle,b:&ComputedStyle,p:f32,out:&mut ComputedStyle) {
            match id {$(P::$id=>{
                let (x,y)=(&a.$group.$($f)*,&b.$group.$($f)*);
                let value=if p==0.{x.clone()}else if p==1.{y.clone()}else{mix(x,y,p,$mix)};
                put!(out,$group,[$($f)*],value);
            },)* P::TextDecorationColor=>out.box_style.text_decoration_color=Some(color(decoration(a),decoration(b),p)),_=>{}}
        }
    };
}
fn decoration(s: &ComputedStyle) -> Color {
    s.box_style.text_decoration_color.unwrap_or(s.inherited.color)
}
fn integer(a: &i32, b: &i32, p: f32) -> i32 {
    (lerp(*a as f32, *b as f32, p) + 0.5).floor() as i32
}
animatable! {
    Color: inherited [color] => |a,b,p|color(*a,*b,p);
    FontSize: inherited [font_size] => |a,b,p|positive(*a,*b,p);
    FontWeight: inherited [font_weight] => |a,b,p|lerp(*a as f32,*b as f32,p).round().clamp(1.,1000.) as u16;
    LineHeight: inherited [line_height] => |a,b,p|line_height(*a,*b,p);
    LetterSpacing: inherited [letter_spacing] => |a,b,p|lerp(*a,*b,p);
    WordSpacing: inherited [word_spacing] => |a,b,p|lerp(*a,*b,p);
    Visibility: inherited [visibility] => |a,b,p|visibility(*a,*b,p);
    TextIndent: inherited [text_indent] => |a,b,p|length(a,b,p,false);
    BorderSpacingH: inherited [border_spacing_h] => |a,b,p|positive(*a,*b,p);
    BorderSpacingV: inherited [border_spacing_v] => |a,b,p|positive(*a,*b,p);
    Width: box_style [width] => |a,b,p|size(a,b,p,true);
    Height: box_style [height] => |a,b,p|size(a,b,p,true);
    MinWidth: box_style [min_width] => |a,b,p|size(a,b,p,true);
    MinHeight: box_style [min_height] => |a,b,p|size(a,b,p,true);
    MaxWidth: box_style [max_width] => |a,b,p|size(a,b,p,true);
    MaxHeight: box_style [max_height] => |a,b,p|size(a,b,p,true);
    FlexBasis: box_style [flex_basis] => |a,b,p|size(a,b,p,true);
    MarginTop: box_style [margin.top] => |a,b,p|size(a,b,p,false);
    Top: box_style [inset.top] => |a,b,p|size(a,b,p,false);
    PaddingTop: box_style [padding.top] => |a,b,p|length(a,b,p,true);
    BorderTopWidth: box_style [border_width.top] => |a,b,p|positive(*a,*b,p);
    BorderTopColor: box_style [border_color[0]] => |a,b,p|color(*a,*b,p);
    MarginRight: box_style [margin.right] => |a,b,p|size(a,b,p,false);
    Right: box_style [inset.right] => |a,b,p|size(a,b,p,false);
    PaddingRight: box_style [padding.right] => |a,b,p|length(a,b,p,true);
    BorderRightWidth: box_style [border_width.right] => |a,b,p|positive(*a,*b,p);
    BorderRightColor: box_style [border_color[1]] => |a,b,p|color(*a,*b,p);
    MarginBottom: box_style [margin.bottom] => |a,b,p|size(a,b,p,false);
    Bottom: box_style [inset.bottom] => |a,b,p|size(a,b,p,false);
    PaddingBottom: box_style [padding.bottom] => |a,b,p|length(a,b,p,true);
    BorderBottomWidth: box_style [border_width.bottom] => |a,b,p|positive(*a,*b,p);
    BorderBottomColor: box_style [border_color[2]] => |a,b,p|color(*a,*b,p);
    MarginLeft: box_style [margin.left] => |a,b,p|size(a,b,p,false);
    Left: box_style [inset.left] => |a,b,p|size(a,b,p,false);
    PaddingLeft: box_style [padding.left] => |a,b,p|length(a,b,p,true);
    BorderLeftWidth: box_style [border_width.left] => |a,b,p|positive(*a,*b,p);
    BorderLeftColor: box_style [border_color[3]] => |a,b,p|color(*a,*b,p);
    BorderTopLeftRadius: box_style [border_radius[0]] => |a,b,p|length(a,b,p,true);
    BorderTopRightRadius: box_style [border_radius[1]] => |a,b,p|length(a,b,p,true);
    BorderBottomRightRadius: box_style [border_radius[2]] => |a,b,p|length(a,b,p,true);
    BorderBottomLeftRadius: box_style [border_radius[3]] => |a,b,p|length(a,b,p,true);
    BackgroundColor: box_style [background_color] => |a,b,p|color(*a,*b,p);
    Opacity: box_style [opacity] => |a,b,p|opacity(*a,*b,p);
    FlexGrow: box_style [flex_grow] => |a,b,p|positive(*a,*b,p);
    FlexShrink: box_style [flex_shrink] => |a,b,p|positive(*a,*b,p);
    ColumnGap: box_style [column_gap] => |a,b,p|length(a,b,p,true);
    RowGap: box_style [row_gap] => |a,b,p|length(a,b,p,true);
    Order: box_style [order] => integer;
    ZIndex: box_style [z_index] => |a:&Option<i32>,b:&Option<i32>,p|match (a,b){(Some(x),Some(y))=>Some(integer(x,y,p)),_=>discrete(a,b,p)};
    Transform: box_style [transform] => |a:&Vec<_>,b:&Vec<_>,p|transform(a,b,p);
    BoxShadow: box_style [box_shadow] => |a:&Vec<_>,b:&Vec<_>,p|shadows(a,b,p);
    TransformOrigin: box_style [transform_origin] => |a:&TransformOrigin,b:&TransformOrigin,p|TransformOrigin{x:length(&a.x,&b.x,p,false),y:length(&a.y,&b.y,p,false)};
    Translate: box_style [translate] => xf::translate;
    Rotate: box_style [rotate] => xf::rotate;
    Scale: box_style [scale] => xf::scale;
}
#[cfg(test)]
mod tests {
    use super::anim_transform::matrix_pair;
    use super::*;
    use crate::TransformOp;
    #[test]
    fn lists_shorthands_and_keyframe_values() {
        let engine = StyleEngine::new();
        let base = ComputedStyle::default();
        let decls=crate::parse_inline_style("-webkit-transition:opacity .2s linear, width 100ms steps(2) -1s;transition-duration:.5s;animation:2 foo, 1s ease-in both paused bar");
        let (s, _) = engine.compute_keyframe_style(&base, None, &decls, Default::default());
        let a = s.box_style.anim.unwrap();
        let ctx = crate::LengthCtx::default();
        for (css, expected) in [("1000000s", 1_000_000.), ("-500000s", -500_000.), ("calc(NaN * 1s)", 0.)] {
            assert_eq!(time_ctx(&crate::tokenize(css), &ctx), Some(expected), "{css}");
        }
        assert!(milliseconds(time_ctx(&crate::tokenize("calc(infinity * 1s)"), &ctx).unwrap()).is_finite());
        assert_eq!(duration_ctx(&crate::tokenize("-1s"), &ctx), None);
        let t = a.resolved_transitions();
        assert_eq!((t.len(), t[0].duration_ms, t[1].duration_ms, t[1].delay_ms), (2, 500., 500., -1000.));
        assert_eq!(t[1].property, TransitionProp::Property(P::Width));
        let list = a.resolved_animations();
        assert_eq!(list[0].name, "foo");
        assert_eq!(list[0].duration_ms, 0.);
        assert_eq!(list[0].iteration_count, AnimationIterationCount::Finite(2.));
        assert_eq!((list[1].fill_mode, list[1].play_state), (AnimationFillMode::Both, AnimationPlayState::Paused));
        assert!(easing(&crate::tokenize("steps(1,jump-none)")).is_none());
        assert!(easing(&crate::tokenize("cubic-bezier(2,0,-1,1)")).is_none());
        let names = "color, background-color, border-color, text-decoration-color, fill, stroke, opacity, transform, filter";
        let decls = crate::parse_inline_style(&format!("transition-property:{names}"));
        let (s, _) = engine.compute_keyframe_style(&base, None, &decls, Default::default());
        let anim = s.box_style.anim.unwrap();
        assert_eq!(anim.css_value(P::TransitionProperty).as_deref(), Some(names));
        assert_eq!(anim.resolved_transitions().len(), 9);
        for &p in &[P::BorderTopColor, P::BorderRightColor, P::BorderBottomColor, P::BorderLeftColor] {
            assert!(anim.transition_property[2].matches(p));
        }
        assert!(!anim.transition_property[2].matches(P::Color));
        assert!(!anim.transition_property[8].matches(P::Opacity));
        assert!(anim.transition_property[6].matches(P::Opacity));
        assert!(anim.shorthand_value("transition").contains("filter 0s ease 0s"));
        let decls = crate::parse_inline_style("animation-timing-function:ease; -webkit-animation-timing-function:var(--t, linear); animation-timing-function:invalid; animation-timing-function:step-end!important");
        assert_eq!(keyframe_timing_function(&decls, &base), Some(TimingFunction::Linear));
    }
    use crate::StyleEngine;
    #[test]
    fn easing_boundaries_and_interpolated_values() {
        for (pos, want, before) in [
            (StepPosition::JumpStart, 0.75, 0.5),
            (StepPosition::JumpEnd, 0.5, 0.25),
            (StepPosition::JumpBoth, 0.6, 0.4),
            (StepPosition::JumpNone, 2. / 3., 1. / 3.),
        ] {
            let f = TimingFunction::Steps(4, pos);
            assert_eq!(eval_timing(f, 0.5, false), want);
            assert_eq!(eval_timing(f, 0.5, true), before);
        }
        let linear = TimingFunction::CubicBezier(0., 0., 1., 1.);
        for t in [0., 0.0001, 0.1, 0.5, 0.99, 1.] {
            assert!((eval_timing(linear, t, false) - t).abs() < 0.000001);
        }
        assert!(eval_timing(TimingFunction::CubicBezier(0.1, 2., 0.9, 2.), 0.5, false) > 1.);
        assert_eq!(color(Color::rgba(255, 0, 0, 0), Color::rgb(0, 0, 255), 0.5), Color::rgba(0, 0, 255, 128));
        assert_eq!(color(Color::rgba(255, 0, 0, 128), Color::rgb(0, 100, 255), 2.), Color::rgb(0, 200, 255));
        let mixed = length(&LengthPercentage::Px(100.), &LengthPercentage::Percent(50.), 0.5, true);
        assert!(matches!(mixed, LengthPercentage::Calc(_)));
        assert_eq!(mixed.resolve(600.), 200.);
        let mut retargeted = mixed;
        for _ in 0..32 {
            retargeted = length(&retargeted, &LengthPercentage::Px(42.), 0.5, true);
            assert!(matches!(&retargeted, LengthPercentage::Calc(node) if matches!(**node, CalcNode::Value { .. })));
        }
        let m = [-2., 1., 0.5, 3., 7., -4.];
        let Some(TransformOp::Matrix(actual)) = matrix_pair(m, m, 0.5) else { panic!("decomposition failed") };
        for (x, y) in actual.into_iter().zip(m) {
            assert!((x - y).abs() < 0.00001);
        }
    }
}
