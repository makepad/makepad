//! Maps, sound and music, and pictures with controls.

use crate::syntax::names;
use super::expr::{self, geo_point, set_geo, wrong, Node};
use super::plots::{data_plots, each, range, Options, Sampler};
use super::{
    Aspect, AudioGraphic, AudioView, ColorMap, Frame2, GeoGraphic, GeoNode, GeoPoint, Graphic, Graphic2D, Node2, Raster, ScoreGraphic,
};
use crate::error::Result;
use crate::expr::numeric::to_real;
use crate::expr::{Attributes, Env, Expr, Registry, SymId};
use std::f64::consts::{PI, TAU};
use std::sync::Arc;

pub(super) fn register(r: &mut Registry) {
    data_plots! { r,
        "GeoGraphics" => geo_graphics, "geo_graphics([geo_marker(...), geo_path(...), geo_disk(...), ...]): a map";
        "GeoListPlot" => geo_list_plot, "geo_list_plot([[latitude, longitude], ...]): places on a map";
        "AudioPlot" => audio_plot, "audio_plot(samples), audio_plot(|t| f, 0..1): sound as a wave";
        "Spectrogram" => spectrogram, "spectrogram(samples), spectrogram(samples, n, step): the frequencies in a sound over time";
        "MusicalScore" => musical_score, "musical_score([0, \"E4\", [0, 4, 7], nil, rule(7, 2), ...]): pitches as notes on staves";
    }
    r.with("Manipulate", Attributes::HOLD_ALL, "manipulate(|a, ...| expr, min..max, ...): expr with a control for each parameter", |env, args| {
        match Manipulate::read(env, args) {
            Ok(m) => Ok(Some(m.to_expr())),
            Err(crate::MathsError::Argument(why)) => {
                env.note(why);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    });
}

/// The point of the unit sphere at a place.
fn on_sphere(p: &GeoPoint) -> [f64; 3] {
    let ((sa, ca), (so, co)) = (p.latitude.to_radians().sin_cos(), p.longitude.to_radians().sin_cos());
    [ca * co, ca * so, sa]
}

/// The great circle from `a` to `b` in steps of at most two degrees, without `a`.
fn geodesic(a: &GeoPoint, b: &GeoPoint, out: &mut Vec<GeoPoint>) {
    let (u, v) = (on_sphere(a), on_sphere(b));
    let dot: f64 = (0..3).map(|i| u[i] * v[i]).sum();
    let across = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
    let sine = across.iter().map(|x| x * x).sum::<f64>().sqrt();
    let angle = sine.atan2(dot);
    if sine < 1e-9 && dot < 0.0 {
        // Every way to the other side of the Earth is as short: this one goes over the north pole, or down a meridian.
        let latitude = if a.latitude.abs() > 89.0 { 0.0 } else { 90.0 };
        let middle = GeoPoint { latitude, longitude: a.longitude };
        geodesic(a, &middle, out);
        geodesic(&middle, b, out);
        return;
    }
    // Steps that are short enough stay as they are, so that a path that was cut already does not change.
    let steps = (angle.to_degrees() / 2.0 - 1e-6).ceil().max(1.0) as usize;
    for k in 1..steps {
        let t = k as f64 / steps as f64;
        let (p, q) = (((1.0 - t) * angle).sin() / sine, (t * angle).sin() / sine);
        let w: [f64; 3] = std::array::from_fn(|i| p * u[i] + q * v[i]);
        out.push(GeoPoint { latitude: w[2].atan2(w[0].hypot(w[1])).to_degrees(), longitude: w[1].atan2(w[0]).to_degrees() });
    }
    out.push(*b);
}

/// A path along great circles, in short steps; one that crosses the date line ends there and goes on at its other side.
pub fn great_circles(places: &[GeoPoint]) -> Vec<Vec<GeoPoint>> {
    let Some(first) = places.first() else { return Vec::new() };
    let mut all = vec![*first];
    places.windows(2).for_each(|w| geodesic(&w[0], &w[1], &mut all));
    let mut out = vec![vec![all[0]]];
    for w in all.windows(2) {
        let (a, b) = (w[0], w[1]);
        let turn = b.longitude - a.longitude;
        if turn.abs() > 180.0 && turn.abs() < 360.0 {
            let edge = 180.0f64.copysign(a.longitude);
            // The rest of the way around, in the direction of the edge.
            let whole = 360.0 - turn.abs();
            let t = ((edge - a.longitude).abs() / whole).clamp(0.0, 1.0);
            let latitude = a.latitude + (b.latitude - a.latitude) * t;
            if let Some(line) = out.last_mut() {
                line.push(GeoPoint { latitude, longitude: edge });
            }
            out.push(vec![GeoPoint { latitude, longitude: -edge }]);
        }
        if let Some(line) = out.last_mut() {
            line.push(b);
        }
    }
    // One that starts or ends on the date line leaves no stub.
    out.iter_mut().for_each(|l| l.dedup());
    out.retain(|l| l.len() > 1);
    out
}

/// A place by its name, if a `GeoPosition` for names is known; anything else as it is.
fn place(env: &mut Env, e: &Expr) -> Result<Expr> {
    let name = match (e, e.args_of("GeoPosition")) {
        (Expr::Str(_), _) => e,
        (_, Some([name @ Expr::Str(_)])) => name,
        _ => return Ok(e.clone()),
    };
    let found = env.apply(&Expr::sym("GeoPosition"), vec![name.clone()])?;
    if geo_point(&found).is_ok() { Ok(found) } else { wrong(format!("{name} is no known place: write geo_position([latitude, longitude])")) }
}

fn is_place(e: &Expr) -> bool {
    e.items().is_some_and(|i| i.len() == 2 && i.iter().all(|x| to_real(x).is_some()))
}

/// The parts of a map with named places found, and bare lists of coordinates as paths.
fn located(env: &mut Env, e: &Expr) -> Result<Expr> {
    let places = |env: &mut Env, e: &Expr| Ok(Expr::list(each(e).iter().map(|p| place(env, p)).collect::<Result<Vec<_>>>()?));
    if let Some(items) = e.items() {
        if items.len() > 1 && items.iter().all(is_place) {
            return Ok(Expr::call("GeoPath", [e.clone()]));
        }
        return Ok(Expr::list(items.iter().map(|i| located(env, i)).collect::<Result<Vec<_>>>()?));
    }
    Ok(match e.as_call() {
        Some((head @ ("GeoMarker" | "GeoDisk"), [at, rest @ ..])) => Expr::call(head, std::iter::once(place(env, at)?).chain(rest.iter().cloned()).collect::<Vec<_>>()),
        Some((head @ ("GeoPath" | "GeoPolygon" | "Polygon"), [at])) => Expr::call(head, [places(env, at)?]),
        Some(("Point", [at])) if is_place(at) || !at.is_list() => Expr::call("GeoMarker", [place(env, at)?]),
        Some(("Point", [at])) => Expr::list(each(&places(env, at)?).into_iter().map(|p| Expr::call("GeoMarker", [p])).collect::<Vec<_>>()),
        Some(("GeoPosition", _)) => place(env, e)?,
        Some(("Style", [inner, rest @ ..])) => Expr::call("Style", std::iter::once(located(env, inner)?).chain(rest.iter().cloned()).collect::<Vec<_>>()),
        _ => e.clone(),
    })
}

fn sampled(nodes: Vec<GeoNode>) -> Vec<GeoNode> {
    nodes.into_iter().flat_map(|n| match n {
        GeoNode::Group(inner) => vec![GeoNode::Group(sampled(inner))],
        GeoNode::Path(places) => great_circles(&places).into_iter().map(GeoNode::Path).collect(),
        other => vec![other],
    }).collect()
}

fn geo_graphics(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut g = GeoGraphic { nodes: sampled(GeoNode::read_all(&located(env, e)?)?), ..Default::default() };
    for (name, value) in expr::options(rest)? {
        set_geo(&mut g, name, value)?;
    }
    Ok(Graphic::Geo(g))
}

fn geo_list_plot(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut options = Options::new("GeoListPlot", rest)?;
    let styles = options.styles("PlotStyle")?;
    let joined = options.flag("Joined", false)?;
    let labels = options.take("GeoLabels").or_else(|| options.take("LabelingFunction")).map(|e| each(&e));
    let mut g = GeoGraphic::default();
    for name in ["GeoRange", "PlotLabel"] {
        if let Some(value) = options.take(name) {
            set_geo(&mut g, name, value)?;
        }
    }
    options.none_left()?;
    // A place is a pair, a GeoPosition or a name, alone or with its label: place -> label.
    let bare = |e: &Expr| e.args_of("Rule").map_or(e, |r| &r[0]).clone();
    let single = |e: &Expr| {
        let e = bare(e);
        is_place(&e) || e.args_of("GeoPosition").is_some() || matches!(e, Expr::Str(_))
    };
    let items = each(e);
    let sets = if single(e) { vec![vec![e.clone()]] } else if items.iter().all(single) { vec![items] } else { items.iter().map(each).collect() };
    let mut number = 0;
    for (i, set) in sets.iter().enumerate() {
        let (mut places, mut markers) = (Vec::new(), Vec::new());
        for p in set {
            let at = geo_point(&place(env, &bare(p))?)?;
            let own = p.args_of("Rule").and_then(|r| r.get(1)).cloned();
            let label = own.or_else(|| labels.as_ref().and_then(|l| l.get(number)).cloned());
            number += 1;
            places.push(at);
            markers.push(GeoNode::Marker { at, label });
        }
        let mut group: Vec<GeoNode> = super::plots::styled(i, &[], &styles).into_iter().map(GeoNode::Style).collect();
        if joined {
            group.extend(great_circles(&places).into_iter().map(GeoNode::Path));
        }
        group.extend(markers);
        g.nodes.push(GeoNode::Group(group));
    }
    if number == 0 {
        return wrong("there are no places to show");
    }
    Ok(Graphic::Geo(g))
}

/// Sound from samples, a list for each channel, a sound that is one already, or a function of time. Takes `SampleRate`, and
/// the range of time off the front of the arguments.
fn sound<'a>(env: &mut Env, name: &'static str, e: &Expr, rest: &'a [Expr]) -> Result<(AudioGraphic, &'a [Expr], Options)> {
    let time = rest.first().filter(|r| r.args_of("List").is_some_and(|l| l.len() == 3 && l[0].as_sym().is_some()));
    let rest = &rest[usize::from(time.is_some())..];
    let given = rest.iter().take_while(|a| !matches!(a.as_call(), Some(("Rule", _)))).count();
    let (positional, rest) = rest.split_at(given);
    let mut options = Options::new(name, rest)?;
    let rate = options.take("SampleRate").map(|e| match &e {
        // A rate may be 44.1 kHz.
        Expr::Quantity(_) => crate::num::UnitExpr::named("Hz").and_then(|hz| super::plots::magnitude(&e, &hz)).map_or_else(|| wrong(format!("`{e}` is no sample rate")), Ok),
        _ => expr::number(&e),
    }).transpose()?;
    if rate.is_some_and(|r| !(r > 0.0) || !r.is_finite()) {
        return wrong("the sample rate is above 0");
    }
    let mut g = AudioGraphic { rate: rate.unwrap_or(44100.0), channels: Vec::new(), view: AudioView::Waveform };
    if let Expr::Graphic(given) = e {
        let Graphic::Audio(audio) = &**given else { return wrong(format!("{} takes sound, not another picture", names::of_head(name))) };
        g = AudioGraphic { rate: rate.unwrap_or(audio.rate), ..audio.clone() };
    } else if let Some(time) = time {
        let t = range(time)?;
        let mut f = Sampler::new(env, std::slice::from_ref(e), &[t.x], &[t.lo + 0.382 * (t.hi - t.lo)])?;
        let count = ((t.hi - t.lo) * g.rate).round().max(1.0);
        // As the sound goes on a card: nothing beyond 1, and silence where there is no value.
        let samples = (0..count as usize).map(|i| f.value(&[t.lo + i as f64 / g.rate])).map(|y| if y.is_finite() { y } else { 0.0 }).collect();
        f.finish()?;
        g.channels.push(samples);
    } else if let Some(samples) = e.to_f64s().or_else(|| each(e).iter().map(to_real).collect()) {
        g.channels.push(samples.into());
    } else {
        let (samples, values) = expr::matrix(e)?;
        g.channels = values.chunks_exact(samples.max(1)).map(Arc::from).collect();
    }
    let count: usize = g.channels.iter().map(|c| c.len()).sum();
    if count == 0 {
        return wrong("there is no sound to show");
    }
    env.charge(count as u64)?;
    Ok((g, positional, options))
}

fn audio_plot(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let (g, positional, options) = sound(env, "AudioPlot", e, rest)?;
    if let Some(extra) = positional.first() {
        return wrong(format!("`{extra}` is no option of audio_plot"));
    }
    options.none_left()?;
    Ok(Graphic::Audio(AudioGraphic { view: AudioView::Waveform, ..g }))
}

/// The discrete Fourier transform in place, for a power of two (Cooley-Tukey, decimation in time).
fn transform(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = if bits == 0 { 0 } else { i.reverse_bits() >> (usize::BITS - bits) };
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut half = 1;
    while half < n {
        for k in 0..half {
            let (s, c) = (-PI * k as f64 / half as f64).sin_cos();
            for a in (k..n).step_by(2 * half) {
                let b = a + half;
                let (x, y) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                (re[b], im[b]) = (re[a] - x, im[a] - y);
                re[a] += x;
                im[a] += y;
            }
        }
        half *= 2;
    }
}

/// The sizes of the frequencies `0, rate/n, ...` below half the rate in windows of `n` samples (a power of 2) every `step`:
/// a full sine of size 1 gives 1. One row of `n / 2` numbers for each window.
pub fn short_time_spectrum(samples: &[f64], n: usize, step: usize) -> Vec<Vec<f64>> {
    // Hann's window, which fades both ends.
    let window: Vec<f64> = (0..n).map(|i| 0.5 - 0.5 * (TAU * i as f64 / n as f64).cos()).collect();
    let frames = if samples.len() <= n { 1 } else { (samples.len() - n).div_ceil(step.max(1)) + 1 };
    (0..frames).map(|k| {
        let from = k * step;
        let mut re: Vec<f64> = window.iter().enumerate().map(|(i, w)| w * samples.get(from + i).copied().unwrap_or(0.0)).collect();
        let mut im = vec![0.0; n];
        transform(&mut re, &mut im);
        // The window halves a sine, and its other half is at the negative frequency.
        (0..n / 2).map(|k| re[k].hypot(im[k]) * if k == 0 { 2.0 } else { 4.0 } / n as f64).collect()
    }).collect()
}

fn spectrogram(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let (g, positional, mut options) = sound(env, "Spectrogram", e, rest)?;
    let count = |e: &Expr, least: i64| e.as_i64().filter(|n| *n >= least).map_or_else(|| wrong(format!("`{e}` is no number of samples from {least}")), |n| Ok(n as usize));
    // The channels together.
    let length = g.channels.iter().map(|c| c.len()).max().unwrap_or(0);
    let samples: Vec<f64> = (0..length).map(|i| g.channels.iter().filter_map(|c| c.get(i)).sum::<f64>() / g.channels.len() as f64).collect();
    // As fine in time as in frequency: a window near the square root of the length.
    let usual = ((length as f64).log2() / 2.0 + 1.0).round().clamp(4.0, 11.0) as u32;
    let n = positional.first().map_or(Ok(1 << usual), |e| count(e, 2))?.checked_next_power_of_two().unwrap_or(2);
    let step = positional.get(1).map_or(Ok((n / 4).max(length / 1200).max(1)), |e| count(e, 1))?;
    if let Some(extra) = positional.get(2) {
        return wrong(format!("Spectrogram[samples, n, step] takes no `{extra}`"));
    }
    env.charge((length / step + 1) as u64 * n as u64)?;
    let colors = options.color_map(env, ColorMap::Inferno)?;
    let mut frame = Frame2 { frame: true, aspect: Aspect::Ratio(0.618), ..Default::default() };
    frame.x.label = Some(Expr::string("s"));
    frame.y.label = Some(Expr::string("Hz"));
    options.frame2(&mut frame)?;
    let frames = short_time_spectrum(&samples, n, step);
    // Decibels below the loudest.
    let loudest = frames.iter().flatten().fold(0.0f64, |a, b| a.max(*b));
    let floor = -90.0;
    let level = |x: f64| if x > 0.0 { (20.0 * (x / loudest).log10()).max(floor) } else { floor };
    let columns = frames.len();
    let values: Vec<f64> = (0..n / 2).flat_map(|k| frames.iter().map(move |f| f[k])).map(level).collect();
    // Each number stands in the middle of its cell: at the middle of its window and at its frequency.
    let (seconds, hertz) = (step as f64 / g.rate, g.rate / n as f64);
    let start = (0.5 * n as f64 - 0.5 * step as f64) / g.rate;
    let raster = Raster {
        columns,
        values: values.into(),
        min: [start, -0.5 * hertz],
        max: [start + columns as f64 * seconds, (n / 2) as f64 * hertz - 0.5 * hertz],
        range: [floor, 0.0],
        colors,
    };
    frame.x.range = frame.x.range.or(Some([raster.min[0], raster.max[0]]));
    frame.y.range = frame.y.range.or(Some([0.0, raster.max[1]]));
    Ok(Graphic::D2(Graphic2D { nodes: vec![Node2::Raster(raster)], frame }))
}

fn musical_score(_: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut options = Options::new("MusicalScore", rest)?;
    let tempo = options.take("Tempo").map(|e| expr::number(&e)).transpose()?;
    let beats = options.take("NoteDuration").unwrap_or_else(Expr::one);
    let midi = options.flag("MIDI", false)?;
    options.none_left()?;
    if tempo.is_some_and(|t| !(t > 0.0) || !t.is_finite()) {
        return wrong("the tempo is a number of beats per minute above 0");
    }
    if let Expr::Graphic(given) = e {
        let Graphic::Score(score) = &**given else { return wrong("musical_score takes notes, not another picture") };
        return Ok(Graphic::Score(ScoreGraphic { tempo: tempo.unwrap_or(score.tempo), ..score.clone() }));
    }
    // MIDI calls middle C 60, here it is 0.
    let pitch = |p: &Expr| -> Result<Expr> {
        let one = |p: &Expr| match (midi, to_real(p)) {
            (true, Some(n)) => Expr::Real(n - 60.0),
            _ => p.clone(),
        };
        Ok(p.items().map_or_else(|| one(p), |chord| Expr::list(chord.iter().map(one).collect::<Vec<_>>())))
    };
    let notes = each(e).iter().map(|n| match n.as_call() {
        Some(("SoundNote", [p, rest @ ..])) => Ok(Expr::call("SoundNote", std::iter::once(pitch(p)?).chain(rest.iter().cloned()).collect::<Vec<_>>())),
        Some(("Rule", [p, beats])) => Ok(Expr::call("SoundNote", [pitch(p)?, beats.clone()])),
        _ => Ok(Expr::call("SoundNote", [pitch(n)?, beats.clone()])),
    }).collect::<Result<Vec<_>>>()?;
    let tempo = Expr::rule(Expr::sym("Tempo"), Expr::Real(tempo.unwrap_or(120.0)));
    Graphic::from_expr(&Expr::call("Sound", [Expr::list(notes), tempo]))
}

/// What a control can be set to.
#[derive(Clone, Debug, PartialEq)]
pub enum Setting {
    /// Any number from the first to the second, or each `step` between them.
    Between { from: f64, to: f64, step: Option<f64> },
    Choice(Vec<Expr>),
}

/// A parameter the reader changes.
#[derive(Clone, Debug, PartialEq)]
pub struct Control {
    pub name: SymId,
    /// What to call it, if not by its name.
    pub label: Option<Expr>,
    pub initial: Expr,
    pub setting: Setting,
}

/// `manipulate(body, [a, 0, 1], ...)`: an expression that is evaluated anew for each setting of its controls.
#[derive(Clone, Debug, PartialEq)]
pub struct Manipulate {
    pub body: Expr,
    pub controls: Vec<Control>,
}

impl Manipulate {
    /// From the arguments of `manipulate(...)`, with the ends of the controls evaluated and the body as it is.
    pub fn read(env: &mut Env, args: &[Expr]) -> Result<Manipulate> {
        let Some((body, specs)) = args.split_first() else { return wrong("manipulate(|a, ...| expr, from..to, ...)") };
        let controls = specs.iter().map(|spec| {
            let bad = || wrong(format!("`{spec}` is no control: a range `from..to`, a list of choices, or {{range: from..to, start: a, step: d, label: t}}"));
            let Some([named, rest @ ..]) = spec.args_of("List") else { return bad() };
            let (name, start, label) = match (named, named.args_of("List")) {
                (Expr::Sym(a), _) => (*a, None, None),
                (_, Some([Expr::Sym(a), start])) => (*a, Some(env.evaluate(start)?), None),
                (_, Some([Expr::Sym(a), start, label])) => (*a, Some(env.evaluate(start)?), Some(env.evaluate(label)?)),
                _ => return bad(),
            };
            let rest = rest.iter().map(|e| env.evaluate(e)).collect::<Result<Vec<_>>>()?;
            let (setting, first) = match &rest[..] {
                [choices] if choices.is_list() => {
                    let choices = each(choices);
                    let Some(first) = choices.first().cloned() else { return bad() };
                    (Setting::Choice(choices), first)
                }
                [from, to, step @ ..] if step.len() <= 1 => {
                    let step = step.first().map(expr::number).transpose()?;
                    let ends = (expr::number(from)?, expr::number(to)?);
                    if !(ends.0 < ends.1) || step.is_some_and(|s| !(s > 0.0)) {
                        return bad();
                    }
                    (Setting::Between { from: ends.0, to: ends.1, step }, from.clone())
                }
                _ => return bad(),
            };
            Ok(Control { name, label, initial: start.unwrap_or(first), setting })
        }).collect::<Result<_>>()?;
        Ok(Manipulate { body: body.clone(), controls })
    }

    /// The controls of an expression that is a `Manipulate`.
    pub fn from_expr(env: &mut Env, e: &Expr) -> Option<Result<Manipulate>> {
        Some(Manipulate::read(env, e.args_of("Manipulate")?))
    }

    pub fn to_expr(&self) -> Expr {
        let controls = self.controls.iter().map(|c| {
            let named = [Expr::Sym(c.name), c.initial.clone()].into_iter().chain(c.label.clone()).collect::<Vec<_>>();
            let mut spec = vec![Expr::list(named)];
            match &c.setting {
                Setting::Between { from, to, step } => spec.extend([Some(*from), Some(*to), *step].into_iter().flatten().map(Expr::Real)),
                Setting::Choice(all) => spec.push(Expr::list(all.clone())),
            }
            Expr::list(spec)
        });
        Expr::call("Manipulate", std::iter::once(self.body.clone()).chain(controls).collect::<Vec<_>>())
    }

    /// The body with these values for the controls, in order; the initial ones for those that are missing.
    pub fn at(&self, env: &mut Env, values: &[Expr]) -> Result<Expr> {
        fn set(env: &mut Env, m: &Manipulate, i: usize, values: &[Expr]) -> Result<Expr> {
            let Some(c) = m.controls.get(i) else { return env.evaluate(&m.body) };
            let value = values.get(i).unwrap_or(&c.initial).clone();
            env.with_value(c.name, Some(value), |env| set(env, m, i + 1, values))
        }
        set(env, self, 0, values)
    }
}
