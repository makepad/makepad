//! SVG SMIL animation parser and runtime interpolation.
//! Fixes `rotate(angle, cx, cy)` pivot order, supports `discrete` / `spline` (`keySplines`) /
//! `paced` `calcMode`, and pre-parses SMIL path morph keyframes at load time.

use crate::color::parse_color;
use crate::document::*;
use crate::path::{PathCmd, VectorPath};
use crate::path_data::parse_path_data;
use crate::values::{parse_duration, parse_f32};
use crate::xml::XmlArenaNode;

/// Pre-parsed keyframes for `<animate attributeName="d" ...>` (zero per-frame `d` re-parsing).
#[derive(Clone, Debug, Default)]
pub struct PreparedPathAnim {
    pub paths: Vec<VectorPath>,
}

impl PreparedPathAnim {
    pub fn from_animate(anim: &SvgAnimate) -> Option<Self> {
        if !matches!(anim.attribute, AnimateAttribute::D) {
            return None;
        }
        let mut paths = Vec::new();
        if let Some(ref vals) = anim.values {
            for s in vals {
                let mut p = VectorPath::new();
                parse_path_data(s, &mut p);
                paths.push(p);
            }
        } else {
            let mut pa = VectorPath::new();
            let mut pb = VectorPath::new();
            parse_path_data(anim.from.as_deref().unwrap_or(""), &mut pa);
            parse_path_data(anim.to.as_deref().unwrap_or(""), &mut pb);
            paths.push(pa);
            paths.push(pb);
        }
        (!paths.is_empty()).then_some(Self { paths })
    }
}

// ---- Parsing from XmlArenaNode ----

pub fn parse_animate_node(node: &XmlArenaNode) -> SvgAnimate {
    let mut anim = SvgAnimate::default();
    if let Some(v) = node.attr("attributename") {
        anim.attribute = match v.trim().to_ascii_lowercase().as_str() {
            "fill" => AnimateAttribute::Fill,
            "stroke" => AnimateAttribute::Stroke,
            "stroke-width" => AnimateAttribute::StrokeWidth,
            "opacity" => AnimateAttribute::Opacity,
            "fill-opacity" => AnimateAttribute::FillOpacity,
            "stroke-opacity" => AnimateAttribute::StrokeOpacity,
            "transform" => AnimateAttribute::Transform,
            "d" => AnimateAttribute::D,
            "r" => AnimateAttribute::R,
            "cx" => AnimateAttribute::Cx,
            "cy" => AnimateAttribute::Cy,
            "rx" => AnimateAttribute::Rx,
            "ry" => AnimateAttribute::Ry,
            "x" => AnimateAttribute::X,
            "y" => AnimateAttribute::Y,
            "width" => AnimateAttribute::Width,
            "height" => AnimateAttribute::Height,
            other => AnimateAttribute::Custom(other.to_owned()),
        };
    }
    if let Some(v) = node.attr("from") { anim.from = Some(v.to_owned()); }
    if let Some(v) = node.attr("to") { anim.to = Some(v.to_owned()); }
    if let Some(v) = node.attr("values") {
        anim.values = Some(v.split(';').map(|s| s.trim().to_owned()).collect());
    }
    if let Some(v) = node.attr("keytimes") {
        anim.key_times = Some(v.split(';').filter_map(parse_f32).collect());
    }
    if let Some(v) = node.attr("keysplines") {
        anim.key_splines = Some(parse_key_splines(v));
    }
    if let Some(v) = node.attr("dur").and_then(parse_duration) { anim.dur = v; }
    if let Some(v) = node.attr("begin").and_then(parse_duration) { anim.begin = v; }
    if let Some(v) = node.attr("repeatcount") { anim.repeat_count = parse_repeat_count(v); }
    if let Some(v) = node.attr("calcmode") { anim.calc_mode = parse_calc_mode(v); }
    if let Some(v) = node.attr("fill") { anim.fill = parse_anim_fill(v); }
    anim
}

pub fn parse_animate_transform_node(node: &XmlArenaNode) -> SvgAnimateTransform {
    let mut anim = SvgAnimateTransform::default();
    if let Some(v) = node.attr("type") {
        anim.kind = match v.trim().to_ascii_lowercase().as_str() {
            "scale" => AnimateTransformType::Scale,
            "rotate" => AnimateTransformType::Rotate,
            "skewx" => AnimateTransformType::SkewX,
            "skewy" => AnimateTransformType::SkewY,
            _ => AnimateTransformType::Translate,
        };
    }
    if let Some(v) = node.attr("from") { anim.from = Some(v.to_owned()); }
    if let Some(v) = node.attr("to") { anim.to = Some(v.to_owned()); }
    if let Some(v) = node.attr("values") {
        anim.values = Some(v.split(';').map(|s| s.trim().to_owned()).collect());
    }
    if let Some(v) = node.attr("keytimes") {
        anim.key_times = Some(v.split(';').filter_map(parse_f32).collect());
    }
    if let Some(v) = node.attr("dur").and_then(parse_duration) { anim.dur = v; }
    if let Some(v) = node.attr("begin").and_then(parse_duration) { anim.begin = v; }
    if let Some(v) = node.attr("repeatcount") { anim.repeat_count = parse_repeat_count(v); }
    if let Some(v) = node.attr("calcmode") { anim.calc_mode = parse_calc_mode(v); }
    if let Some(v) = node.attr("fill") { anim.fill = parse_anim_fill(v); }
    anim
}

fn parse_calc_mode(s: &str) -> AnimateCalcMode {
    match s.trim().to_ascii_lowercase().as_str() {
        "discrete" => AnimateCalcMode::Discrete,
        "paced" => AnimateCalcMode::Paced,
        "spline" => AnimateCalcMode::Spline,
        _ => AnimateCalcMode::Linear,
    }
}

fn parse_anim_fill(s: &str) -> AnimateFill {
    match s.trim().to_ascii_lowercase().as_str() {
        "freeze" => AnimateFill::Freeze,
        _ => AnimateFill::Remove,
    }
}

fn parse_repeat_count(s: &str) -> RepeatCount {
    let s = s.trim();
    if s.eq_ignore_ascii_case("indefinite") {
        RepeatCount::Indefinite
    } else if let Some(n) = parse_f32(s) {
        RepeatCount::Count(n.max(0.0))
    } else {
        RepeatCount::Count(1.0)
    }
}

fn parse_key_splines(s: &str) -> Vec<[f32; 4]> {
    s.split(';')
        .filter_map(|seg| {
            let mut vals = [0.0f32; 4];
            let mut count = 0;
            for p in seg.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
                if !p.is_empty() && count < 4 {
                    vals[count] = parse_f32(p)?.clamp(0.0, 1.0);
                    count += 1;
                }
            }
            (count == 4).then_some(vals)
        })
        .collect()
}

// ---- Runtime Interpolation ----

pub fn animation_local_time(
    anim_begin: f32,
    anim_dur: f32,
    repeat_count: &RepeatCount,
    fill: &AnimateFill,
    time: f32,
) -> Option<f32> {
    if !(anim_dur > 0.0 && anim_dur.is_finite() && anim_begin.is_finite() && time.is_finite()) {
        return None;
    }
    let local = time - anim_begin;
    if local < 0.0 {
        return None;
    }
    let total_dur = match repeat_count {
        RepeatCount::Indefinite => f32::INFINITY,
        RepeatCount::Count(n) => anim_dur * n.max(0.0),
    };
    if local >= total_dur {
        if total_dur == 0.0 { return None; }
        match fill {
            AnimateFill::Freeze => {
                let fraction = (total_dur / anim_dur).fract();
                Some(if fraction > 0.0 { fraction * anim_dur } else { anim_dur })
            },
            AnimateFill::Remove => None,
        }
    } else {
        Some(local % anim_dur)
    }
}

pub fn animation_progress(local_time: f32, dur: f32) -> f32 {
    if !(dur > 0.0 && dur.is_finite()) {
        return 1.0;
    }
    (local_time / dur).clamp(0.0, 1.0)
}

/// Solves CSS/SMIL cubic-bezier easing `(x1, y1, x2, y2)` at normalized time `x in [0, 1]`.
pub fn eval_cubic_spline(spline: [f32; 4], x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.0 { return 0.0; }
    if x >= 1.0 { return 1.0; }
    let [x1, y1, x2, y2] = spline;
    let sample = |a: f32, b: f32, u: f32| -> f32 {
        let inv = 1.0 - u;
        3.0 * inv * inv * u * a + 3.0 * inv * u * u * b + u * u * u
    };
    let deriv = |a: f32, b: f32, u: f32| -> f32 {
        let inv = 1.0 - u;
        3.0 * inv * inv * a + 6.0 * inv * u * (b - a) + 3.0 * u * u * (1.0 - b)
    };
    // Newton-Raphson first, falling back to bisection for flat derivatives.
    let mut u = x;
    for _ in 0..8 {
        let err = sample(x1, x2, u) - x;
        if err.abs() < 1e-5 {
            return sample(y1, y2, u).clamp(0.0, 1.0);
        }
        let d = deriv(x1, x2, u);
        if d.abs() < 1e-6 {
            break;
        }
        u = (u - err / d).clamp(0.0, 1.0);
    }
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    u = x;
    for _ in 0..16 {
        let sx = sample(x1, x2, u);
        if (sx - x).abs() < 1e-5 {
            break;
        }
        if sx < x { lo = u; } else { hi = u; }
        u = 0.5 * (lo + hi);
    }
    sample(y1, y2, u).clamp(0.0, 1.0)
}

pub fn interpolate_values_index(
    progress: f32,
    num_values: usize,
    key_times: Option<&[f32]>,
) -> (usize, usize, f32) {
    interpolate_with_mode(progress, num_values, key_times, None, &AnimateCalcMode::Linear)
}

pub fn interpolate_with_mode(
    progress: f32,
    num_values: usize,
    key_times: Option<&[f32]>,
    key_splines: Option<&[[f32; 4]]>,
    calc_mode: &AnimateCalcMode,
) -> (usize, usize, f32) {
    if num_values <= 1 {
        return (0, 0, 0.0);
    }
    let last = num_values - 1;
    let progress = progress.clamp(0.0, 1.0);

    if matches!(calc_mode, AnimateCalcMode::Discrete) {
        if let Some(kt) = key_times {
            if kt.len() == num_values {
                let mut idx = 0;
                for (i, &t) in kt.iter().enumerate() {
                    if progress >= t { idx = i; }
                }
                return (idx, idx, 0.0);
            }
        }
        let idx = ((progress * num_values as f32).floor() as usize).min(last);
        return (idx, idx, 0.0);
    }

    let (ia, ib, mut seg_t) = if let Some(kt) = key_times.filter(|k| k.len() == num_values) {
        let mut found = (last - 1, last, 1.0);
        for i in 1..kt.len() {
            if progress <= kt[i] {
                let range = kt[i] - kt[i - 1];
                let t = if range > 1e-6 { ((progress - kt[i - 1]) / range).clamp(0.0, 1.0) } else { 0.0 };
                found = (i - 1, i, t);
                break;
            }
        }
        found
    } else {
        let seg_len = 1.0 / last as f32;
        let idx = ((progress / seg_len).floor() as usize).min(last - 1);
        let t = ((progress - idx as f32 * seg_len) / seg_len).clamp(0.0, 1.0);
        (idx, idx + 1, t)
    };

    if matches!(calc_mode, AnimateCalcMode::Spline) {
        if let Some(splines) = key_splines {
            if let Some(&sp) = splines.get(ia) {
                seg_t = eval_cubic_spline(sp, seg_t);
            }
        }
    }
    (ia, ib, seg_t)
}

fn paced_index(progress: f32, dists: &[f32]) -> (usize, usize, f32) {
    let total: f32 = dists.iter().sum();
    if dists.is_empty() || total <= 1e-6 {
        return interpolate_values_index(progress, dists.len() + 1, None);
    }
    let target = progress.clamp(0.0, 1.0) * total;
    let mut acc = 0.0f32;
    for (i, &d) in dists.iter().enumerate() {
        if acc + d >= target || i + 1 == dists.len() {
            let t = if d > 1e-6 { ((target - acc) / d).clamp(0.0, 1.0) } else { 0.0 };
            return (i, i + 1, t);
        }
        acc += d;
    }
    (dists.len() - 1, dists.len(), 1.0)
}

pub fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

pub fn lerp_color(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32), t: f32) -> (f32, f32, f32, f32) {
    (lerp_f32(a.0, b.0, t), lerp_f32(a.1, b.1, t), lerp_f32(a.2, b.2, t), lerp_f32(a.3, b.3, t))
}

pub fn eval_color_animation(anim: &SvgAnimate, time: f32) -> Option<(f32, f32, f32, f32)> {
    let local = animation_local_time(anim.begin, anim.dur, &anim.repeat_count, &anim.fill, time)?;
    let progress = animation_progress(local, anim.dur);
    let colors: Vec<(f32, f32, f32, f32)> = if let Some(ref vals) = anim.values {
        if vals.is_empty() { return None; }
        vals.iter().map(|s| parse_color(s).unwrap_or((0.0, 0.0, 0.0, 1.0))).collect()
    } else {
        vec![
            anim.from.as_deref().and_then(parse_color).unwrap_or((0.0, 0.0, 0.0, 1.0)),
            anim.to.as_deref().and_then(parse_color).unwrap_or((0.0, 0.0, 0.0, 1.0)),
        ]
    };
    if colors.len() == 1 {
        return Some(colors[0]);
    }
    let (ia, ib, t) = if matches!(anim.calc_mode, AnimateCalcMode::Paced) {
        let dists: Vec<f32> = colors.windows(2).map(|w| {
            let (a, b) = (w[0], w[1]);
            ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2) + (b.2 - a.2).powi(2) + (b.3 - a.3).powi(2)).sqrt()
        }).collect();
        paced_index(progress, &dists)
    } else {
        interpolate_with_mode(progress, colors.len(), anim.key_times.as_deref(), anim.key_splines.as_deref(), &anim.calc_mode)
    };
    Some(lerp_color(colors[ia], colors[ib], t))
}

pub fn eval_float_animation(anim: &SvgAnimate, time: f32) -> Option<f32> {
    let local = animation_local_time(anim.begin, anim.dur, &anim.repeat_count, &anim.fill, time)?;
    let progress = animation_progress(local, anim.dur);
    let nums: Vec<f32> = if let Some(ref vals) = anim.values {
        if vals.is_empty() { return None; }
        vals.iter().map(|s| parse_f32(s).unwrap_or(0.0)).collect()
    } else {
        vec![
            anim.from.as_deref().and_then(parse_f32).unwrap_or(0.0),
            anim.to.as_deref().and_then(parse_f32).unwrap_or(0.0),
        ]
    };
    if nums.len() == 1 {
        return Some(nums[0]);
    }
    let (ia, ib, t) = if matches!(anim.calc_mode, AnimateCalcMode::Paced) {
        let dists: Vec<f32> = nums.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
        paced_index(progress, &dists)
    } else {
        interpolate_with_mode(progress, nums.len(), anim.key_times.as_deref(), anim.key_splines.as_deref(), &anim.calc_mode)
    };
    Some(lerp_f32(nums[ia], nums[ib], t))
}

pub fn eval_transform_animation(anim: &SvgAnimateTransform, time: f32) -> Option<Transform2d> {
    let local = animation_local_time(anim.begin, anim.dur, &anim.repeat_count, &anim.fill, time)?;
    let progress = animation_progress(local, anim.dur);
    let keyframes: Vec<([f32; 3], usize)> = if let Some(ref vals) = anim.values {
        if vals.is_empty() { return None; }
        vals.iter().map(|s| parse_number_list(s)).collect()
    } else {
        let a = anim.from.as_deref().map(parse_number_list).unwrap_or(([0.0; 3], 0));
        let b = anim.to.as_deref().map(parse_number_list).unwrap_or(([0.0; 3], 0));
        if a.1 == 0 || b.1 == 0 { return None; }
        vec![a, b]
    };
    if keyframes.len() == 1 {
        return Some(numbers_to_transform(&anim.kind, &keyframes[0].0[..keyframes[0].1]));
    }
    let (ia, ib, t) = if matches!(anim.calc_mode, AnimateCalcMode::Paced) {
        let dists: Vec<f32> = keyframes.windows(2).map(|w| {
            let n = w[0].1.min(w[1].1);
            (0..n).map(|k| (w[1].0[k] - w[0].0[k]).powi(2)).sum::<f32>().sqrt()
        }).collect();
        paced_index(progress, &dists)
    } else {
        interpolate_with_mode(progress, keyframes.len(), anim.key_times.as_deref(), None, &anim.calc_mode)
    };
    let (va, va_n) = keyframes[ia];
    let (vb, vb_n) = keyframes[ib];
    let count = va_n.min(vb_n);
    let mut interp = [0.0f32; 3];
    for i in 0..count {
        interp[i] = lerp_f32(va[i], vb[i], t);
    }
    Some(numbers_to_transform(&anim.kind, &interp[..count]))
}

fn parse_number_list(s: &str) -> ([f32; 3], usize) {
    let mut vals = [0.0f32; 3];
    let mut count = 0;
    for p in s.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        if !p.is_empty() && count < 3 {
            if let Some(v) = parse_f32(p) {
                vals[count] = v;
                count += 1;
            }
        }
    }
    (vals, count)
}

fn numbers_to_transform(kind: &AnimateTransformType, nums: &[f32]) -> Transform2d {
    match kind {
        AnimateTransformType::Translate => {
            Transform2d::translate(nums.first().copied().unwrap_or(0.0), nums.get(1).copied().unwrap_or(0.0))
        }
        AnimateTransformType::Scale => {
            let sx = nums.first().copied().unwrap_or(1.0);
            Transform2d::scale(sx, nums.get(1).copied().unwrap_or(sx))
        }
        AnimateTransformType::Rotate => {
            let angle = nums.first().copied().unwrap_or(0.0).to_radians();
            if nums.len() >= 3 {
                // rotate(a, cx, cy) = translate(cx, cy) * rotate(a) * translate(-cx, -cy)
                // Because `a.then(b)` applies `a` first then `b`, translate(-cx,-cy) runs first!
                Transform2d::rotate_around(angle, nums[1], nums[2])
            } else {
                Transform2d::rotate(angle)
            }
        }
        AnimateTransformType::SkewX => Transform2d::skew_x(nums.first().copied().unwrap_or(0.0).to_radians()),
        AnimateTransformType::SkewY => Transform2d::skew_y(nums.first().copied().unwrap_or(0.0).to_radians()),
    }
    .validate_or_identity()
}

/// Evaluates pre-parsed SMIL path morph animation (zero per-frame `d` string parsing).
pub fn eval_prepared_path_animation(
    prepared: &PreparedPathAnim,
    anim: &SvgAnimate,
    time: f32,
) -> Option<VectorPath> {
    let local = animation_local_time(anim.begin, anim.dur, &anim.repeat_count, &anim.fill, time)?;
    let progress = animation_progress(local, anim.dur);
    if prepared.paths.is_empty() {
        return None;
    }
    if prepared.paths.len() == 1 {
        return Some(prepared.paths[0].clone());
    }
    let (ia, ib, t) = interpolate_with_mode(
        progress,
        prepared.paths.len(),
        anim.key_times.as_deref(),
        anim.key_splines.as_deref(),
        &anim.calc_mode,
    );
    Some(lerp_paths(&prepared.paths[ia], &prepared.paths[ib], t))
}

/// Compatibility entry point for path morphing animation.
pub fn eval_path_animation(anim: &SvgAnimate, time: f32) -> Option<VectorPath> {
    let prepared = PreparedPathAnim::from_animate(anim)?;
    eval_prepared_path_animation(&prepared, anim, time)
}

fn lerp_paths(a: &VectorPath, b: &VectorPath, t: f32) -> VectorPath {
    let mut result = VectorPath::new();
    let len = a.cmds.len().min(b.cmds.len());
    for i in 0..len {
        match (&a.cmds[i], &b.cmds[i]) {
            (PathCmd::MoveTo(ax, ay), PathCmd::MoveTo(bx, by)) => {
                result.move_to(lerp_f32(*ax, *bx, t), lerp_f32(*ay, *by, t));
            }
            (PathCmd::LineTo(ax, ay), PathCmd::LineTo(bx, by)) => {
                result.line_to(lerp_f32(*ax, *bx, t), lerp_f32(*ay, *by, t));
            }
            (
                PathCmd::BezierTo(ax1, ay1, ax2, ay2, ax, ay),
                PathCmd::BezierTo(bx1, by1, bx2, by2, bx, by),
            ) => {
                result.bezier_to(
                    lerp_f32(*ax1, *bx1, t), lerp_f32(*ay1, *by1, t),
                    lerp_f32(*ax2, *bx2, t), lerp_f32(*ay2, *by2, t),
                    lerp_f32(*ax, *bx, t), lerp_f32(*ay, *by, t),
                );
            }
            (PathCmd::Close, PathCmd::Close) => result.close(),
            _ => result.cmds.push(a.cmds[i].clone()),
        }
    }
    for i in len..a.cmds.len() {
        result.cmds.push(a.cmds[i].clone());
    }
    result
}

impl SvgDocument {
    /// Samples the SVG 2 scene at an absolute document time. The original stays
    /// immutable so fill="remove" and seeking restore the underlying attributes.
    pub fn sampled_at(&self, time: f32) -> Self {
        let mut frame = self.clone();
        frame.sample_time = Some(time);
        sample_nodes(&mut frame.nodes, time);
        for def in frame.defs.nodes_by_id.values_mut() {
            sample_nodes(std::slice::from_mut(&mut def.scene), time);
        }
        for mask in frame.defs.masks.values_mut() { sample_nodes(&mut mask.children, time); }
        for clip in frame.defs.clip_paths.values_mut() { sample_nodes(&mut clip.children, time); }
        for pattern in frame.defs.patterns.values_mut() { sample_nodes(&mut pattern.children, time); }
        frame
    }
}

impl SvgSceneNode {
    /// The end of this node's animation interval, including future starts.
    pub fn animation_end(&self) -> f32 {
        fn end(start: f32, dur: f32, repeat: RepeatCount) -> f32 {
            if !start.is_finite() || !dur.is_finite() || dur <= 0.0 { return 0.0; }
            match repeat {
                RepeatCount::Indefinite => f32::INFINITY,
                RepeatCount::Count(n) if n > 0.0 => start + n * dur,
                RepeatCount::Count(_) => 0.0,
            }
        }
        self.animations.iter().map(|a| end(a.begin, a.dur, a.repeat_count))
            .chain(self.animate_transforms.iter().map(|a| end(a.begin, a.dur, a.repeat_count)))
            .fold(0.0, f32::max)
    }
}

pub(crate) fn sample_nodes(nodes: &mut [SvgSceneNode], time: f32) {
    use crate::transform::SvgTransformOp;
    use crate::values::SvgLen::Px;
    use AnimateAttribute as A;
    use SvgSceneKind as K;

    let mut stack: Vec<_> = nodes.iter_mut().collect();
    while let Some(node) = stack.pop() {
        let mut paths = node.prepared_path_anims.iter();
        for anim in &node.animations {
            match anim.attribute {
                A::D => {
                    let Some(prepared) = paths.next() else { continue };
                    if let K::Path { path } = &mut node.kind {
                        if let Some(value) = eval_prepared_path_animation(prepared, anim, time) { *path = value; }
                    }
                }
                A::Fill | A::Stroke => {
                    let Some((r, g, b, a)) = eval_color_animation(anim, time) else { continue };
                    let paint = Some(SvgPaint::Color(r, g, b, a));
                    let target = if matches!(anim.attribute, A::Fill) { &mut node.style.fill } else { &mut node.style.stroke };
                    if let K::Text { spans, .. } = &mut node.kind {
                        for span in spans {
                            let child = if matches!(anim.attribute, A::Fill) { &mut span.style.fill } else { &mut span.style.stroke };
                            if child == target { *child = paint.clone(); }
                        }
                    }
                    *target = paint;
                }
                _ => {
                    let Some(v) = eval_float_animation(anim, time).filter(|v| v.is_finite()) else { continue };
                    match (&anim.attribute, &mut node.kind) {
                        (A::Opacity, _) => node.style.opacity = v.clamp(0.0, 1.0),
                        (A::FillOpacity, _) => node.style.fill_opacity = v.clamp(0.0, 1.0),
                        (A::StrokeOpacity, _) => node.style.stroke_opacity = v.clamp(0.0, 1.0),
                        (A::StrokeWidth, _) => {
                            node.style.stroke_width = v.max(0.0);
                            node.style.stroke_width_len = Px(node.style.stroke_width);
                        }
                        (A::X, K::Rect { x, .. } | K::Text { x, .. } | K::Use { x, .. }
                            | K::NestedSvg { x, .. } | K::Image { x, .. } | K::ForeignObject { x, .. }) => *x = Px(v),
                        (A::Y, K::Rect { y, .. } | K::Text { y, .. } | K::Use { y, .. }
                            | K::NestedSvg { y, .. } | K::Image { y, .. } | K::ForeignObject { y, .. }) => *y = Px(v),
                        (A::Width, K::Rect { width, .. } | K::Image { width, .. } | K::ForeignObject { width, .. }) => *width = Px(v),
                        (A::Height, K::Rect { height, .. } | K::Image { height, .. } | K::ForeignObject { height, .. }) => *height = Px(v),
                        (A::Width, K::NestedSvg { width, .. } | K::Use { width, .. }) => *width = Some(Px(v)),
                        (A::Height, K::NestedSvg { height, .. } | K::Use { height, .. }) => *height = Some(Px(v)),
                        (A::Cx, K::Circle { cx, .. } | K::Ellipse { cx, .. }) => *cx = Px(v),
                        (A::Cy, K::Circle { cy, .. } | K::Ellipse { cy, .. }) => *cy = Px(v),
                        (A::R, K::Circle { r, .. }) => *r = Px(v),
                        (A::Rx, K::Ellipse { rx, .. }) => *rx = Px(v),
                        (A::Ry, K::Ellipse { ry, .. }) => *ry = Px(v),
                        (A::Rx, K::Rect { rx, .. }) => *rx = Some(Px(v)),
                        (A::Ry, K::Rect { ry, .. }) => *ry = Some(Px(v)),
                        _ => {}
                    }
                }
            }
        }
        for anim in &node.animate_transforms {
            if let Some(xf) = eval_transform_animation(anim, time) {
                node.transform = xf;
                node.transform_ops.clear();
                node.transform_ops.push(SvgTransformOp::Matrix(xf.to_array()));
            }
        }
        if let K::Group(children) | K::NestedSvg { children, .. } = &mut node.kind {
            stack.extend(children);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_svg_with, SvgParseOptions};

    #[test]
    fn sample_scene_preserves_base_and_applies_smil_before_layout() {
        let doc = parse_svg_with(r#"<svg><g><circle cx="3" cy="5" r="2" fill="red">
            <animate attributeName="cx" from="0" to="20" dur="2s"/>
            <animate attributeName="fill" from="red" to="blue" dur="2s" fill="freeze"/>
            <animateTransform type="translate" from="0 0" to="6 0" dur="2s" fill="freeze" repeatCount="1.5"/>
        </circle></g></svg>"#, &SvgParseOptions::web()).unwrap();
        let circle = |doc: &SvgDocument| {
            let SvgSceneKind::Group(group) = &doc.nodes[0].kind else { unreachable!() };
            let SvgSceneKind::Circle { cx, .. } = group[0].kind else { unreachable!() };
            (cx.resolve(100.), group[0].style.fill.clone(), group[0].transform.apply(0., 0.).0)
        };
        assert_eq!(circle(&doc.sampled_at(1.)), (10., Some(SvgPaint::Color(0.5, 0., 0.5, 1.)), 3.));
        assert_eq!(circle(&doc.sampled_at(4.)), (3., Some(SvgPaint::Color(0., 0., 1., 1.)), 3.));
        assert_eq!(circle(&doc), (3., Some(SvgPaint::Color(1., 0., 0., 1.)), 0.));
    }
}
