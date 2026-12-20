#![forbid(unsafe_code)]
//! CSS Easing 2 linear() stops. Store input positions as percentages, preserving
//! coincident points so a discontinuity can be sampled from either side.
use super::number_ctx;
use crate::calc::{clean_f64, parse_percentage};
use crate::values::split_components;
use crate::{LengthCtx, Token};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    input: f64,
    output: f32,
}

// Every resolved point is finite, and both signs of zero compare equal.
impl Eq for Point {}
impl std::hash::Hash for Point {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.input + 0.).to_bits().hash(state);
        (self.output + 0.).to_bits().hash(state);
    }
}

fn finite(n: f32) -> f32 {
    if n.is_nan() { 0. } else { n.clamp(f32::MIN, f32::MAX) }
}

/// Each stop is a number and optionally one or two consecutive percentages,
/// in either order. The specified CSSOM keeps omissions and two-position stops.
pub(super) fn parse(args: &[&[Token]], ctx: &LengthCtx, mut specified: Option<&mut Vec<String>>) -> Option<Arc<Curve>> {
    if args.len() < 2 { return None; }
    let mut points = Vec::with_capacity(args.len());
    let mut last_input = f64::NEG_INFINITY;
    let mut nan = false;
    for (i, arg) in args.iter().enumerate() {
        let parts = split_components(arg);
        let (number, positions) = match parts.as_slice() {
            [first, rest @ ..] if rest.len() <= 2 && number_ctx(first, ctx).is_some() => (*first, rest),
            [rest @ .., last] if rest.len() <= 2 => (*last, rest),
            _ => return None,
        };
        let output = number_ctx(number, ctx)?;
        nan |= output.is_nan();
        let output = finite(output);
        if positions.is_empty() {
            let input = if i == 0 { 0. } else if i + 1 == args.len() { last_input.max(100.) } else { f64::NEG_INFINITY };
            if input.is_finite() { last_input = input; }
            points.push(Point { input, output });
        } else {
            for position in positions {
                last_input = last_input.max(clean_f64(finite(parse_percentage(position, ctx)?)));
                points.push(Point { input: last_input, output });
            }
        }
        if let Some(css) = specified.as_deref_mut() {
            let mut stop = super::specified_number(number);
            for p in positions {
                stop.push(' ');
                stop.push_str(&super::specified_number(p));
            }
            css.push(stop);
        }
    }
    // Resolve each run of omitted positions between the enclosing specified inputs.
    let mut left = 0;
    for right in 1..points.len() {
        let end = points[right].input;
        if !end.is_finite() { continue; }
        let start = points[left].input;
        for i in left + 1..right {
            points[i].input = start + (end - start) * (i - left) as f64 / (right - left) as f64;
        }
        left = right;
    }
    if nan {
        if let Some(css) = specified { *css = text(&points); }
    }
    Some(Arc::new(Curve { points, id: OnceLock::new() }))
}

fn text(points: &[Point]) -> Vec<String> {
    points.iter().map(|p| {
        let pct = format!("{:.6}", p.input);
        format!("{} {}%", p.output, pct.trim_end_matches('0').trim_end_matches('.'))
    }).collect()
}

// The runtime's TimingFunction is copied into animation tracks. Only resolved
// functions get an ID. The style and CSSOM paths keep their own stop lists.
#[derive(Debug)]
pub struct Curve {
    points: Vec<Point>,
    id: OnceLock<usize>,
}

impl PartialEq for Curve {
    fn eq(&self, other: &Self) -> bool { self.points == other.points }
}
impl Eq for Curve {}
impl std::hash::Hash for Curve {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) { self.points.hash(state); }
}

impl Curve {
    pub(super) fn id(self: &Arc<Self>) -> usize {
        *self.id.get_or_init(|| {
            static NEXT: AtomicUsize = AtomicUsize::new(1);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            CURVES.lock().unwrap_or_else(|e| e.into_inner()).insert(id, Arc::downgrade(self));
            id
        })
    }

    pub(super) fn css_text(&self) -> String {
        format!("linear({})", text(&self.points).join(", "))
    }
}

// A transition may outlive its originating style. Keep curves in the
// engine's arena, and only weak, self-removing handles in the directory.
static CURVES: Mutex<BTreeMap<usize, Weak<Curve>>> = Mutex::new(BTreeMap::new());

impl Drop for Curve {
    fn drop(&mut self) {
        if let Some(id) = self.id.get() {
            CURVES.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        }
    }
}

#[derive(Default)]
pub(crate) struct Curves(Mutex<HashSet<Arc<Curve>>>);

impl Curves {
    pub(crate) fn retain(&self, easing: &mut super::Easing) {
        if let super::Easing::Piecewise(curve) = easing {
            let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(shared) = entries.get(curve) {
                if !Arc::ptr_eq(shared, curve) { *curve = Arc::clone(shared); }
            } else {
                entries.insert(Arc::clone(curve));
            }
        }
    }
}

/// Standalone parsing has no engine argument. Its copyable handles live
/// with the calling thread, independently of computed-style arenas.
pub(super) fn standalone(mut easing: super::Easing) -> super::TimingFunction {
    thread_local! { static SCRIPT: Curves = Curves::default(); }
    if matches!(easing, super::Easing::Piecewise(_)) {
        SCRIPT.with(|curves| curves.retain(&mut easing));
    }
    easing.resolve()
}

pub(crate) fn get(id: usize) -> Option<Arc<Curve>> {
    CURVES.lock().unwrap_or_else(|e| e.into_inner()).get(&id)?.upgrade()
}

pub(super) fn eval(id: usize, progress: f32, before: bool) -> f32 {
    let Some(curve) = get(id) else { return progress };
    let points = &curve.points;
    let t = f64::from(progress * 100.);
    let i = points.partition_point(|p| p.input < t || (!before && p.input == t));
    let right = i.clamp(1, points.len() - 1);
    let (a, b) = (points[right - 1], points[right]);
    if a.input == b.input {
        return if i == 0 { a.output } else { b.output };
    }
    let u = (t - a.input) / (b.input - a.input);
    (f64::from(a.output) + u * (f64::from(b.output) - f64::from(a.output))) as f32
}

#[cfg(test)]
mod tests {
    use crate::{eval_timing, get_inline_property, parse_timing_function, tokenize};

    #[test]
    fn linear_normalizes_and_samples_coincident_inputs() {
        let parse = |s| parse_timing_function(&tokenize(s));
        let f = parse("linear(0, 25% 1, 2 10% 50%, 0, -1)").unwrap();
        assert_eq!(f.css_text(), "linear(0 0%, 1 25%, 2 25%, 2 50%, 0 75%, -1 100%)");
        assert_eq!(eval_timing(f, 0.25, true), 1.);
        assert_eq!(eval_timing(f, 0.25, false), 2.);
        assert_eq!(eval_timing(f, 0.625, false), 1.);
        let f = parse("linear(1 50%, 2 75%)").unwrap();
        assert_eq!(eval_timing(f, 0., false), -1.);
        assert_eq!(eval_timing(f, 1., false), 3.);
        let prop = "animation-timing-function";
        assert_eq!(get_inline_property(&format!("{prop}:linear(0% 40% 1, 2), step-end"), prop),
            "linear(1 0% 40%, 2), steps(1)");
        for v in ["linear(1)", "linear(1 0% 10%)", "linear(0% 1 10%,1)", "linear(0,1 0px)", "linear(1,2,)"] {
            assert!(parse(v).is_none(), "{v}");
        }
    }

    #[test]
    fn named_curves_and_legacy_steps_round_trip() {
        for (input, css) in [
            ("EASE-iN-oUt", "ease-in-out"), ("step-end", "steps(1)"),
            ("step-start", "steps(1, start)"), ("steps(2, END)", "steps(2)"),
            ("steps(2, jUmp-start)", "steps(2, jump-start)"),
        ] {
            let parsed = parse_timing_function(&tokenize(input)).unwrap();
            assert_eq!(parsed.css_text(), css);
            assert_eq!(parse_timing_function(&tokenize(css)), Some(parsed));
        }
    }

    #[test]
    fn easing_extrapolates_overshooting_input() {
        let sample = |s, t| eval_timing(parse_timing_function(&tokenize(s)).unwrap(), t, false);
        assert_eq!(sample("step-start", 1.5), 2.);
        assert_eq!(sample("step-end", -0.5), -1.);
        assert_eq!(sample("linear(0, 2)", -0.5), -1.);
        assert_eq!(sample("cubic-bezier(0.5, 1, 0.5, 0)", 1.25), 1.5);
        assert_eq!(sample("cubic-bezier(0, 1, 1, 1)", -0.25), 0.);
    }

    #[test]
    fn math_in_easing_preserves_specified_forms() {
        let v = "linear(0,1 calc(10% + 15%),2), cubic-bezier(calc(-1),0,calc(2),1)";
        let text = get_inline_property(&format!("transition-timing-function:{v}"), "transition-timing-function");
        assert_eq!(text, "linear(0, 1 calc(25%), 2), cubic-bezier(calc(-1), 0, calc(2), 1)");
        let f = parse_timing_function(&tokenize("cubic-bezier(calc(-1),0,calc(2),1)")).unwrap();
        assert_eq!(f.css_text(), "cubic-bezier(0, 0, 1, 1)");
    }
}
