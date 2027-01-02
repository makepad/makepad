//! Signals: Fourier transforms of any length, convolution, spectra, filters and sound.

use super::linalg::{work, Data, Scalar, Tensor};
use super::Module;
use crate::cas::held;
use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, plus, to_quantity};
use crate::expr::functions::bad;
use crate::expr::numeric::{to_real, NumProg};
use crate::expr::{Attributes, Env, Expr, Registry, SymId};
use crate::graphics::{AudioGraphic, AudioView, Graphic};
use crate::num::{convert, BigRat, Cx, UnitExpr};
use std::f64::consts::PI;

type Outcome = Result<Option<Expr>>;

pub const MODULE: Module = Module { register, numeric: &[], derivatives: &[], partials: &[] };

/// The arguments before the first option, and the options by name.
pub(super) fn split_options(args: &[Expr]) -> Result<(&[Expr], Vec<(&'static str, Expr)>)> {
    let at = args.iter().position(|a| matches!(a.args_of("Rule"), Some([Expr::Sym(_), _]))).unwrap_or(args.len());
    let options = args[at..].iter().map(|a| match a.args_of("Rule") {
        Some([Expr::Sym(name), value]) => Ok((name.name(), value.clone())),
        _ => bad(format!("`{a}` is no option")),
    });
    Ok((&args[..at], options.collect::<Result<_>>()?))
}

pub(super) fn unknown_option<T>(name: &str) -> Result<T> {
    bad(format!("there is no option `{}` here", crate::syntax::names::of_head(name)))
}

pub(super) fn number(e: &Expr) -> Result<f64> {
    to_real(e).filter(|x| x.is_finite()).ok_or_else(|| MathsError::Argument(format!("`{e}` is not a number")))
}

pub(super) fn count(e: &Expr) -> Result<usize> {
    e.as_i64().and_then(|n| usize::try_from(n).ok()).filter(|n| *n > 0).ok_or_else(|| MathsError::Argument(format!("`{e}` is not a positive whole number")))
}

// Transforms

/// `sum x[j] e^(sign 2 pi i j k / n)` in place, for a power of 2 (Cooley and Tukey).
fn radix2(x: &mut [Cx], sign: f64) {
    let n = x.len();
    if n < 2 {
        return;
    }
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if i < j {
            x.swap(i, j);
        }
    }
    // Each root on its own: products of roots would gather errors.
    let roots: Vec<Cx> = (0..n / 2).map(|k| Cx::polar(1.0, sign * 2.0 * PI * k as f64 / n as f64)).collect();
    let mut half = 1;
    while half < n {
        let stride = n / (2 * half);
        for block in x.chunks_exact_mut(2 * half) {
            let (low, high) = block.split_at_mut(half);
            for ((a, b), w) in low.iter_mut().zip(high).zip(roots.iter().step_by(stride)) {
                let t = *b * *w;
                (*a, *b) = (*a + t, *a - t);
            }
        }
        half *= 2;
    }
}

/// `sum x[j] e^(b 2 pi i j k / n)` for any length and any `b`, as a convolution with a chirp (Bluestein).
fn chirp(x: &[Cx], b: f64) -> Vec<Cx> {
    let n = x.len();
    let size = (2 * n - 1).next_power_of_two();
    // e^(b pi i k^2 / n), with whole turns taken off before rounding where b is whole.
    let turn = 2 * n as i128;
    let phase = |k: usize| {
        let square = k as i128 * k as i128;
        let halves = if b.fract() == 0.0 && b.abs() < 1e9 { (b as i128 * square).rem_euclid(turn) as f64 } else { (b * square as f64) % turn as f64 };
        Cx::polar(1.0, PI * halves / n as f64)
    };
    let chirp: Vec<Cx> = (0..n).map(phase).collect();
    let mut signal = vec![Cx::default(); size];
    let mut filter = vec![Cx::default(); size];
    for k in 0..n {
        signal[k] = x[k] * chirp[k];
        filter[k] = chirp[k].conj();
        filter[(size - k) % size] = chirp[k].conj();
    }
    radix2(&mut signal, 1.0);
    radix2(&mut filter, 1.0);
    signal.iter_mut().zip(&filter).for_each(|(s, f)| *s = *s * *f);
    radix2(&mut signal, -1.0);
    (0..n).map(|k| (signal[k] * chirp[k]).scale(1.0 / size as f64)).collect()
}

/// `sum x[j] e^(b 2 pi i j k / n)`, unscaled.
pub(crate) fn transform(mut x: Vec<Cx>, b: f64) -> Vec<Cx> {
    if x.len().is_power_of_two() && b.abs() == 1.0 {
        radix2(&mut x, b);
        return x;
    }
    if x.is_empty() { x } else { chirp(&x, b) }
}

/// Pays for a transform of `n` points.
fn pay(env: &mut Env, n: usize) -> Result<()> {
    work(env, n.saturating_mul(40 * (n.max(2).ilog2() as usize + 1)))
}

/// Imaginary parts that are only rounding, dropped.
fn tidy(values: Vec<Cx>) -> Data {
    let largest = values.iter().fold(0.0f64, |m, z| m.max(z.abs()));
    let small = 4.0 * f64::EPSILON * (values.len().max(2) as f64).log2() * largest;
    if values.iter().all(|z| z.im.abs() <= small) { Data::Real(values.iter().map(|z| z.re).collect()) } else { Data::Complex(values) }
}

/// A numeric array of any rank transformed along every index.
fn fourier(args: &[Expr], inverse: bool, env: &mut Env) -> Outcome {
    let (args, options) = split_options(args)?;
    let [list] = args else { return Ok(None) };
    let (mut a, mut b) = (0.0, 1.0);
    for (name, value) in options {
        match (name, value.items().as_deref()) {
            ("FourierParameters", Some([x, y])) => (a, b) = (number(x)?, number(y)?),
            ("FourierParameters", _) => return bad("fourier_parameters are [a, b]"),
            _ => return unknown_option(name),
        }
    }
    let Some(t) = Tensor::read(list).filter(|t| !t.shape.is_empty() && !t.shape.contains(&0)).and_then(Tensor::numeric) else { return Ok(None) };
    let mut values: Vec<Cx> = match t.data {
        Data::Real(v) => v.into_iter().map(Cx::real).collect(),
        Data::Complex(v) => v,
        _ => return Ok(None),
    };
    let mut stride = 1;
    for &n in t.shape.iter().rev() {
        let scale = (n as f64).powf(if inverse { -0.5 * (1.0 + a) } else { -0.5 * (1.0 - a) });
        for start in (0..values.len()).filter(|k| k / stride % n == 0) {
            pay(env, n)?;
            let line = transform((0..n).map(|i| values[start + i * stride]).collect(), if inverse { -b } else { b });
            line.into_iter().enumerate().for_each(|(i, z)| values[start + i * stride] = z.scale(scale));
        }
        stride *= n;
    }
    Ok(Some(Tensor { shape: t.shape, data: tidy(values) }.into_expr()))
}

/// `sum x[j] cos(pi (j + 1/2) k / n) / sqrt(n)`, by one transform of the even entries and the odd ones backwards.
fn cosine(x: &[f64]) -> Vec<f64> {
    let n = x.len();
    let folded = (0..n).map(|i| Cx::real(if 2 * i < n { x[2 * i] } else { x[2 * (n - i) - 1] })).collect();
    let scale = 1.0 / (n as f64).sqrt();
    transform(folded, -1.0).into_iter().enumerate().map(|(k, z)| (z * Cx::polar(scale, -PI * k as f64 / (2 * n) as f64)).re).collect()
}

/// `(y[0] + 2 sum y[k] cos(pi (j + 1/2) k / n)) / sqrt(n)`, which undoes [`cosine`].
fn inverse_cosine(y: &[f64]) -> Vec<f64> {
    let n = y.len();
    let scale = 1.0 / (n as f64).sqrt();
    let spectrum = (0..n).map(|k| Cx::new(y[k], if k == 0 { 0.0 } else { -y[n - k] }) * Cx::polar(scale, PI * k as f64 / (2 * n) as f64)).collect();
    let folded = transform(spectrum, 1.0);
    (0..n).map(|j| folded[if j % 2 == 0 { j / 2 } else { n - 1 - j / 2 }].re).collect()
}

// Convolution

/// `sum kernel[r] list[s + r]` for every `s` where the kernel fits.
fn correlate<T: Scalar>(kernel: &[T], list: &[T], env: &mut Env) -> Result<Vec<T>> {
    work(env, kernel.len() * list.len())?;
    list.windows(kernel.len()).map(|w| T::dot(kernel, w, env)).collect()
}

/// The same by transforms, for long lists.
fn fast_correlate(kernel: &[Cx], list: &[Cx], env: &mut Env) -> Result<Vec<Cx>> {
    let (m, n) = (kernel.len(), list.len());
    let size = (n + m).next_power_of_two();
    pay(env, size)?;
    let mut k = vec![Cx::default(); size];
    kernel.iter().rev().zip(&mut k).for_each(|(x, k)| *k = *x);
    let mut x = list.to_vec();
    x.resize(size, Cx::default());
    radix2(&mut k, 1.0);
    radix2(&mut x, 1.0);
    x.iter_mut().zip(&k).for_each(|(x, k)| *x = *x * *k);
    radix2(&mut x, -1.0);
    Ok(x[m - 1..n].iter().map(|z| z.scale(1.0 / size as f64)).collect())
}

/// A kernel this long is faster by transforms.
const LONG_KERNEL: usize = 64;

fn correlate_data(kernel: Data, list: Data, env: &mut Env) -> Result<Data> {
    let raise = |v: &[f64]| v.iter().map(|x| Cx::real(*x)).collect::<Vec<_>>();
    Ok(match Data::alike(kernel, list) {
        (Data::Real(k), Data::Real(x)) if k.len() > LONG_KERNEL && x.len() >= k.len() => Data::Real(fast_correlate(&raise(&k), &raise(&x), env)?.iter().map(|z| z.re).collect()),
        (Data::Complex(k), Data::Complex(x)) if k.len() > LONG_KERNEL && x.len() >= k.len() => Data::Complex(fast_correlate(&k, &x, env)?),
        (Data::Real(k), Data::Real(x)) => Data::Real(correlate(&k, &x, env)?),
        (Data::Complex(k), Data::Complex(x)) => Data::Complex(correlate(&k, &x, env)?),
        (Data::Exact(k), Data::Exact(x)) => Data::Exact(correlate(&k, &x, env)?),
        (k, x) => Data::Symbolic(correlate(&k.into_exprs(), &x.into_exprs(), env)?),
    })
}

fn vector(data: Data, len: usize) -> Expr {
    Tensor { shape: vec![len], data }.into_expr()
}

/// `ListConvolve` and, with the kernel the other way round, `ListCorrelate`.
fn convolution(args: &[Expr], reversed: bool, env: &mut Env) -> Outcome {
    let (kernel, list, cycle) = match args {
        [k, x] => (k, x, None),
        [k, x, at] => (k, x, Some(at.as_i64().ok_or_else(|| MathsError::Argument(format!("`{at}` is not a position in the kernel")))?)),
        _ => return Ok(None),
    };
    let (Some(kernel), Some(list)) = (kernel.items(), list.items()) else { return Ok(None) };
    let (m, n) = (kernel.len(), list.len());
    if m == 0 || n == 0 || kernel.iter().chain(list.iter()).any(Expr::is_list) {
        return bad("a kernel and a list of values are needed");
    }
    let mut kernel = kernel.into_owned();
    if reversed {
        kernel.reverse();
    }
    let list = match cycle {
        // The list continued as a cycle, so that every element meets the kernel's element `at`.
        Some(at) => {
            let first = if reversed { at - m as i64 } else { 1 - at };
            env.charge((n + m) as u64)?;
            (0..(n + m - 1) as i64).map(|i| list[(first + i).rem_euclid(n as i64) as usize].clone()).collect()
        }
        None => list.into_owned(),
    };
    let len = (list.len() + 1).saturating_sub(m);
    Ok(Some(vector(correlate_data(Data::of(kernel), Data::of(list), env)?, len)))
}

// Signals

/// Samples, and their rate when they come with one.
struct Signal {
    channels: Vec<Vec<f64>>,
    audio: Option<AudioGraphic>,
}

impl Signal {
    fn read(e: &Expr) -> Option<Signal> {
        if let Expr::Graphic(g) = e {
            let Graphic::Audio(a) = &**g else { return None };
            return Some(Signal { channels: a.channels.iter().map(|c| c.to_vec()).collect(), audio: Some(a.clone()) });
        }
        let t = Tensor::read(e).filter(|t| t.shape.len() == 1 && t.shape[0] > 0)?.numeric()?;
        let Data::Real(v) = t.data else { return None };
        Some(Signal { channels: vec![v], audio: None })
    }

    /// The mean of the channels.
    fn mono(self) -> Vec<f64> {
        let scale = 1.0 / self.channels.len().max(1) as f64;
        let mut channels = self.channels.into_iter();
        let mut out = channels.next().unwrap_or_default();
        for c in channels {
            out.iter_mut().zip(c).for_each(|(x, y)| *x += y);
        }
        out.iter_mut().for_each(|x| *x *= scale);
        out
    }

    /// Each channel through `f`, as the same kind of signal.
    fn map(self, f: &mut dyn FnMut(Vec<f64>) -> Result<Vec<f64>>) -> Result<Expr> {
        let mut channels = self.channels.into_iter().map(f).collect::<Result<Vec<_>>>()?;
        Ok(match self.audio {
            Some(a) => Expr::from(Graphic::Audio(AudioGraphic { channels: channels.into_iter().map(Into::into).collect(), ..a })),
            None => Expr::vector(channels.pop().unwrap_or_default()),
        })
    }
}

fn hann(size: usize) -> Vec<f64> {
    (0..size).map(|i| (PI * i as f64 / size as f64).sin().powi(2)).collect()
}

/// The mean of the squared magnitudes of the unitary transform, over runs of `size` samples every `hop`.
fn periodogram(args: &[Expr], env: &mut Env) -> Outcome {
    let (signal, spec) = match args {
        [s, spec @ ..] if spec.len() <= 2 => (s, spec),
        _ => return Ok(None),
    };
    let Some(signal) = Signal::read(signal).map(Signal::mono) else { return Ok(None) };
    let size = spec.first().map(count).transpose()?.unwrap_or(signal.len());
    let hop = spec.get(1).map(count).transpose()?.unwrap_or(size);
    if size > signal.len() {
        return bad(format!("the signal has only {} samples", signal.len()));
    }
    let mut power = vec![0.0; size];
    let mut runs = 0;
    for run in signal.windows(size).step_by(hop) {
        pay(env, size)?;
        let spectrum = transform(run.iter().map(|x| Cx::real(*x)).collect(), 1.0);
        power.iter_mut().zip(spectrum).for_each(|(p, z)| *p += z.re * z.re + z.im * z.im);
        runs += 1;
    }
    power.iter_mut().for_each(|p| *p /= (size * runs) as f64);
    Ok(Some(Expr::vector(power)))
}

fn short_time(args: &[Expr], env: &mut Env) -> Outcome {
    let (signal, size, hop) = match args {
        [s, n] => (s, count(n)?, count(n)?.div_ceil(2)),
        [s, n, d] => (s, count(n)?, count(d)?),
        _ => return Ok(None),
    };
    let Some(signal) = Signal::read(signal).map(Signal::mono) else { return Ok(None) };
    if size > signal.len() {
        return bad(format!("the signal has only {} samples", signal.len()));
    }
    let window = hann(size);
    let bins = size / 2 + 1;
    let scale = 1.0 / (size as f64).sqrt();
    let mut out = Vec::new();
    for run in signal.windows(size).step_by(hop) {
        pay(env, size)?;
        let spectrum = transform(run.iter().zip(&window).map(|(x, w)| Cx::real(x * w)).collect(), 1.0);
        out.extend(spectrum[..bins].iter().map(|z| z.abs() * scale));
    }
    Ok(Some(Expr::matrix(bins, out)))
}

/// The samples with the first and the last repeated `radius` times, through a kernel of `2 radius + 1`.
fn smooth(kernel: &[f64], x: &[f64], env: &mut Env) -> Result<Vec<f64>> {
    let (Some(first), Some(last)) = (x.first(), x.last()) else { return Ok(Vec::new()) };
    let radius = kernel.len() / 2;
    env.charge((radius + x.len()) as u64)?;
    let mut wide = vec![*first; radius];
    wide.extend_from_slice(x);
    wide.extend(std::iter::repeat_n(*last, radius));
    match correlate_data(Data::Real(kernel.to_vec()), Data::Real(wide), env)? {
        Data::Real(v) => Ok(v),
        _ => Ok(Vec::new()),
    }
}

/// A kernel that passes frequencies below `cutoff` radians per sample: a sinc under Blackman's window, with sum 1.
fn low_kernel(cutoff: f64, radius: usize) -> Vec<f64> {
    let r = radius as i64;
    let mut k: Vec<f64> = (-r..=r)
        .map(|i| {
            let at = PI * i as f64 / (radius + 1) as f64;
            let window = 0.42 + 0.5 * at.cos() + 0.08 * (2.0 * at).cos();
            window * if i == 0 { cutoff / PI } else { (cutoff * i as f64).sin() / (PI * i as f64) }
        })
        .collect();
    let sum: f64 = k.iter().sum();
    k.iter_mut().for_each(|x| *x /= sum);
    k
}

#[derive(Clone, Copy)]
enum Pass {
    Low,
    High,
    Band,
}

/// `[data, cutoff]`, `[data, cutoff, n]`: a filter with a symmetric kernel, which moves nothing in time.
fn filter(args: &[Expr], pass: Pass, env: &mut Env) -> Outcome {
    let (args, options) = split_options(args)?;
    let (data, cutoff, length) = match args {
        [data, cutoff] => (data, cutoff, None),
        [data, cutoff, n] => (data, cutoff, Some(count(n)?)),
        _ => return Ok(None),
    };
    let Some(signal) = Signal::read(data) else { return Ok(None) };
    let mut rate = signal.audio.as_ref().map(|a| a.rate);
    for (name, value) in options {
        match name {
            "SampleRate" => rate = Some(number(&value)?),
            _ => return unknown_option(name),
        }
    }
    // Radians per sample.
    let frequency = |e: &Expr| -> Result<f64> {
        let w = match (to_quantity(e).filter(|q| !q.dim.is_none()), rate) {
            (Some(q), Some(rate)) => 2.0 * PI * convert(&q, &UnitExpr::parse("Hz")?)?.value.to_f64() / rate,
            (Some(_), None) => return bad("a cutoff in Hz needs {sample_rate: r}"),
            (None, rate) => number(e)? / rate.unwrap_or(1.0),
        };
        if w > 0.0 && w <= PI { Ok(w) } else { Err(MathsError::Domain(format!("the cutoff {e} is not between 0 and half the sample rate (Pi radians per sample)"))) }
    };
    let (lo, hi) = match (pass, cutoff.items().as_deref()) {
        (Pass::Band, Some([lo, hi])) => (if lo.is_zero() { 0.0 } else { frequency(lo)? }, frequency(hi)?),
        (Pass::Band, _) => return bad("bandpass_filter takes [low, high]"),
        _ => (frequency(cutoff)?, PI),
    };
    if lo >= hi && matches!(pass, Pass::Band) {
        return bad("bandpass_filter takes [low, high] with low < high");
    }
    // The window turns from pass to stop within 6 pi / radius: a quarter of the narrowest band by default.
    let narrowest = match pass {
        Pass::Band => if lo > 0.0 { lo.min(hi - lo) } else { hi },
        _ => lo,
    };
    signal
        .map(&mut |x| {
            let radius = length.map_or(((24.0 * PI / narrowest).ceil() as usize).min(x.len()), |n| n / 2);
            env.charge(radius as u64)?;
            let mut kernel = match pass {
                Pass::Band => low_kernel(hi, radius),
                _ => low_kernel(lo, radius),
            };
            match pass {
                Pass::Low => {}
                Pass::High => {
                    kernel.iter_mut().for_each(|k| *k = -*k);
                    kernel[radius] += 1.0;
                }
                Pass::Band if lo > 0.0 => kernel.iter_mut().zip(low_kernel(lo, radius)).for_each(|(k, l)| *k -= l),
                Pass::Band => {}
            }
            smooth(&kernel, &x, env)
        })
        .map(Some)
}

fn gaussian(args: &[Expr], env: &mut Env) -> Outcome {
    let [data, sigma] = args else { return Ok(None) };
    let sigma = number(sigma)?;
    if sigma <= 0.0 {
        return bad("gaussian_filter needs a width above 0");
    }
    // Beyond eight widths a double sees nothing.
    let kernel_for = |n: usize| {
        let r = ((8.0 * sigma).ceil() as i64).min(n as i64);
        let mut k: Vec<f64> = (-r..=r).map(|i| (-0.5 * (i as f64 / sigma).powi(2)).exp()).collect();
        let sum: f64 = k.iter().sum();
        k.iter_mut().for_each(|x| *x /= sum);
        k
    };
    if let Some(signal) = Signal::read(data) {
        return signal.map(&mut |x| smooth(&kernel_for(x.len()), &x, env)).map(Some);
    }
    // An image: its rows, then its columns.
    let Some(Tensor { shape, data: Data::Real(mut v) }) = Tensor::read(data).filter(|t| t.shape.len() == 2 && !t.shape.contains(&0)).and_then(Tensor::numeric) else { return Ok(None) };
    let (rows, cols) = (shape[0], shape[1]);
    for (lines, n, across, along) in [(rows, cols, cols, 1), (cols, rows, 1, cols)] {
        let kernel = kernel_for(n);
        for line in 0..lines {
            let x: Vec<f64> = (0..n).map(|i| v[line * across + i * along]).collect();
            smooth(&kernel, &x, env)?.into_iter().enumerate().for_each(|(i, y)| v[line * across + i * along] = y);
        }
    }
    Ok(Some(Expr::matrix(cols, v)))
}

fn moving_average(args: &[Expr], env: &mut Env) -> Outcome {
    let [list, weights] = args else { return Ok(None) };
    let Some(items) = list.items() else { return Ok(None) };
    let weights = match weights.items() {
        Some(w) if !w.is_empty() => {
            let sum = plus(w.to_vec())?;
            w.iter().map(|w| divide(w.clone(), sum.clone())).collect::<Result<Vec<_>>>()?
        }
        _ => {
            let n = count(weights)?;
            if n > items.len() {
                return bad(format!("there are only {} values", items.len()));
            }
            vec![Expr::rat(BigRat::from_ratio(1, n as i64).unwrap_or_else(BigRat::one)); n]
        }
    };
    if weights.len() > items.len() || items.iter().any(Expr::is_list) {
        return bad("moving_average takes a list of values, no shorter than the average");
    }
    let len = items.len() + 1 - weights.len();
    Ok(Some(vector(correlate_data(Data::of(weights), Data::of(items.into_owned()), env)?, len)))
}

/// An expression of time sampled as sound, one channel for each function.
fn generate(env: &mut Env, e: &Expr, specs: &[Expr]) -> Outcome {
    let (specs, options) = split_options(specs)?;
    let [spec] = specs else { return Ok(None) };
    let mut rate = 44100.0;
    let mut view = AudioView::Waveform;
    for (name, value) in options {
        match (name, &value) {
            ("SampleRate", _) => rate = number(&value)?,
            ("View", Expr::Str(v)) if &**v == "Spectrogram" => view = AudioView::Spectrogram,
            ("View", Expr::Str(v)) if &**v == "Waveform" => view = AudioView::Waveform,
            _ => return unknown_option(name),
        }
    }
    let seconds = |e: &Expr| match to_quantity(e).filter(|q| !q.dim.is_none()) {
        Some(q) => Ok(convert(&q, &UnitExpr::parse("s")?)?.value.to_f64()),
        None => number(e),
    };
    let (t, from, to) = match spec.items().as_deref() {
        Some([Expr::Sym(t), to]) => (*t, 0.0, seconds(to)?),
        Some([Expr::Sym(t), from, to]) => (*t, seconds(from)?, seconds(to)?),
        _ => return bad("audio_generate takes a function and 0..duration"),
    };
    if rate <= 0.0 || to <= from {
        return bad("audio_generate needs a rate and a duration above 0");
    }
    let functions = e.items().map_or_else(|| vec![e.clone()], |i| i.into_owned());
    let program = match NumProg::compile(&functions, &[t]) {
        Ok(p) => p,
        Err(MathsError::Argument(why)) => {
            env.note(why);
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let samples = ((to - from) * rate).round().max(1.0);
    env.charge((samples * (program.ops.len() + 8 * functions.len()) as f64 / 8.0) as u64)?;
    let samples = samples as usize;
    let mut channels = vec![Vec::with_capacity(samples); functions.len()];
    let (mut scratch, mut y, mut undefined) = (Vec::new(), vec![0.0; functions.len()], 0usize);
    for i in 0..samples {
        program.run(&[from + i as f64 / rate], &mut scratch, &mut y);
        for (c, y) in channels.iter_mut().zip(&y) {
            undefined += usize::from(!y.is_finite());
            c.push(if y.is_finite() { *y } else { 0.0 });
        }
    }
    if undefined > 0 {
        env.note(format!("{undefined} samples have no real value and are silent"));
    }
    Ok(Some(Expr::from(Graphic::Audio(AudioGraphic { rate, channels: channels.into_iter().map(Into::into).collect(), view }))))
}

/// `audio(samples, rate)` beside the forms with channels and options.
fn audio(args: &[Expr], env: &mut Env) -> Outcome {
    let mut args = args.to_vec();
    if let Some(samples) = args.first_mut() {
        if samples.items().is_some_and(|i| i.first().is_some_and(|x| !x.is_list())) {
            *samples = Expr::list([samples.clone()]);
        }
    }
    if let Some(rate) = args.get_mut(1).filter(|r| to_real(r).is_some()) {
        *rate = Expr::rule(Expr::Sym(SymId::new("SampleRate")), rate.clone());
    }
    match Graphic::from_expr(&Expr::call("Audio", args)) {
        Ok(g) => Ok(Some(g.into())),
        Err(MathsError::Argument(why)) => {
            env.note(why);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// A list of real numbers through `f`.
fn on_reals(args: &[Expr], f: fn(&[f64]) -> Vec<f64>, env: &mut Env) -> Outcome {
    let [list] = args else { return Ok(None) };
    let Some(Data::Real(x)) = Tensor::read(list).filter(|t| t.shape.len() == 1 && t.shape[0] > 0).and_then(Tensor::numeric).map(|t| t.data) else { return Ok(None) };
    pay(env, x.len())?;
    Ok(Some(Expr::vector(f(&x))))
}

fn register(r: &mut Registry) {
    r.function("Fourier", "fourier(list), fourier(list, {fourier_parameters: [a, b]}): the discrete Fourier transform, of any length and rank", |env, args| fourier(args, false, env));
    r.function("InverseFourier", "inverse_fourier(list): undoes `fourier` with the same options", |env, args| fourier(args, true, env));
    r.function("FourierDCT", "fourier_dct(list): the discrete cosine transform of type 2", |env, args| on_reals(args, cosine, env));
    r.function("InverseFourierDCT", "inverse_fourier_dct(list): undoes `fourier_dct`", |env, args| on_reals(args, inverse_cosine, env));
    r.function("ListConvolve", "list_convolve(kernel, list); list_convolve(kernel, list, k): on a cycle", |env, args| convolution(args, true, env));
    r.function("ListCorrelate", "list_correlate(kernel, list); list_correlate(kernel, list, k): on a cycle", |env, args| convolution(args, false, env));
    r.function("PeriodogramArray", "periodogram_array(signal), periodogram_array(signal, n, d): the power at each frequency, averaged over runs of n every d", |env, args| periodogram(args, env));
    r.function("PowerSpectralDensity", "power_spectral_density(signal), as `periodogram_array`", |env, args| periodogram(args, env));
    r.function("ShortTimeFourier", "short_time_fourier(signal, size, hop): a row of magnitudes per run of the signal, from frequency 0 to half the rate", |env, args| short_time(args, env));
    r.function("LowpassFilter", "lowpass_filter(signal, w), lowpass_filter(signal, w, n): without frequencies above w radians per sample", |env, args| filter(args, Pass::Low, env));
    r.function("HighpassFilter", "highpass_filter(signal, w): without frequencies below w radians per sample", |env, args| filter(args, Pass::High, env));
    r.function("BandpassFilter", "bandpass_filter(signal, [w1, w2]): only the frequencies between two", |env, args| filter(args, Pass::Band, env));
    r.function("MovingAverage", "moving_average(list, n), moving_average(list, weights): the mean of each n neighbours", |env, args| moving_average(args, env));
    r.function("GaussianFilter", "gaussian_filter(data, s): smoothed by a bell of standard deviation s, also a matrix", |env, args| gaussian(args, env));
    r.with("AudioGenerate", Attributes::HOLD_ALL, "audio_generate(|t| f, 1..duration, {sample_rate: 44100}): a function of time as sound", |env, args| held(env, args, generate));
    r.function("Audio", "audio(samples, rate), audio([left, right], {sample_rate: rate}): sampled sound", |env, args| audio(args, env));
}
