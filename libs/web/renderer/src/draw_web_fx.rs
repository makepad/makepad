//! Filter passes in list order, and the shader that runs them. Scales are relative to the
//! original device-pixel grid.
use crate::{affine::ColorMatrix, draw_web_calls::premultiplied, paint_plan::FxStage, wt};
use makepad_widgets::*;
use std::sync::Arc;

script_mod! {
    use mod.prelude.widgets_internal.*

    // One pass of a filter chain: a full-target quad into a half-float target. A pixel is taken
    // at its position in device pixels, so the source may be coarser or finer than the target.
    mod.draw.DrawWebFx = set_type_default() do #(DrawWebFx::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba16F
        alpha_blend: false
        image: texture_2d(float)
        content: texture_2d(float)
        filter_color: mod.draw.DrawWebLayer.filter_color
        texel: mod.draw.DrawWebLayer.texel
        bilinear: mod.draw.DrawWebLayer.bilinear
        tap: fn(p: vec2) -> vec4 {
            if self.direct > 0.5 { return self.texel(floor(p)) }
            return self.bilinear(p)
        }
        // The running sum of a box of `d` over a box of `d`: see `kernel_weight`.
        tri: fn(x: float, d: float) -> float {
            if x <= -d { return 0.0 }
            if x <= 0.0 { return (d + x) * (d + x + 1.0) * 0.5 }
            if x < d { return d * d - (d - x) * (d - x - 1.0) * 0.5 }
            return d * d
        }
        pixel: fn() {
            // This pixel's centre in source texels.
            let p = self.pos * self.dst_dev / self.src_scale + self.src_off
            var acc = vec4(0.0)
            if self.mode < 0.5 {
                acc = self.tap(p)
            } else if self.mode < 1.5 {
                // Box average of the cell: `taps` samples across `step` source texels per axis.
                let base = p - self.step * 0.5
                let count = self.taps.x * self.taps.y
                var k = 0.0
                loop {
                    if k >= count { break }
                    let row = floor((k + 0.5) / self.taps.x)
                    let col = k - row * self.taps.x
                    acc = acc + self.bilinear(base + (vec2(col, row) + vec2(0.5, 0.5)) * self.step / self.taps)
                    k = k + 1.0
                }
                acc = acc / count
            } else if self.mode < 2.5 {
                let d = self.kernel
                let r3 = floor(d * 0.5)
                let edge = d - 1.0 + r3
                var n = -edge
                loop {
                    if n > edge { break }
                    let w = self.tri(n + r3, d) - self.tri(n - r3 - 1.0, d)
                    acc = acc + self.tap(p + self.step * n) * w
                    n = n + 1.0
                }
                acc = acc / (d * d * (2.0 * r3 + 1.0))
            } else {
                let c = self.content.sample_lod((self.pos * self.dst_dev + self.content_off) / self.content.size(), 0.0)
                acc = c + self.shadow_color * (self.bilinear(p - self.step).w * (1.0 - c.w))
            }
            return self.filter_color(acc)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebFx {
    #[deref] pub draw_super: DrawQuad,
    #[live] pub mode: f32,
    /// 1 when a tap falls on a source texel centre.
    #[live] pub direct: f32,
    /// Device pixels per source texel.
    #[live] pub src_scale: Vec2f,
    /// The target's size in device pixels.
    #[live] pub dst_dev: Vec2f,
    /// Where the target's first texel is in the source, and in a shadow's content, in their texels.
    #[live] pub src_off: Vec2f,
    #[live] pub content_off: Vec2f,
    /// In source texels: a blur's tap spacing, a cell's size, or a shadow's offset.
    #[live] pub step: Vec2f,
    #[live] pub taps: Vec2f,
    #[live] pub kernel: f32,
    #[live] pub shadow_color: Vec4f,
    #[live] pub filter_enabled: f32,
    #[live] pub filter_r: Vec4f,
    #[live] pub filter_g: Vec4f,
    #[live] pub filter_b: Vec4f,
    #[live] pub filter_a: Vec4f,
    #[live] pub filter_bias: Vec4f,
}

impl DrawWebFx {
    /// Draws `pass` over the whole of the target being drawn (`px` texels, at `dpi`). It reads
    /// `src`: a texture, its device pixels per texel, and the device pixel of it the target
    /// starts at. `content` is what a shadow is drawn behind, a texel per device pixel.
    pub(crate) fn draw_pass(&mut self, cx: &mut Cx2d, pass: &FxPass, (src, src_scale, src_off): (&Texture, (f64, f64), Vec2f),
        (content, content_off): (&Texture, Vec2f), px: (u32, u32), dpi: f64) {
        let ratio = vec2((pass.scale.0 / src_scale.0) as f32, (pass.scale.1 / src_scale.1) as f32);
        self.src_scale = vec2(src_scale.0 as f32, src_scale.1 as f32);
        (self.src_off, self.content_off) = (src_off / self.src_scale, content_off);
        self.dst_dev = vec2((px.0 as f64 * pass.scale.0) as f32, (px.1 as f64 * pass.scale.1) as f32);
        (self.step, self.taps, self.kernel, self.shadow_color) = (ratio, vec2(1.0, 1.0), 0.0, Vec4f::default());
        self.direct = if ratio == vec2(1.0, 1.0) { 1.0 } else { 0.0 };
        self.mode = match &pass.kind {
            FxPassKind::Copy => 0.0,
            FxPassKind::Down => {
                self.taps = vec2(ratio.x.clamp(1.0, 4.0).round(), ratio.y.clamp(1.0, 4.0).round());
                1.0
            }
            FxPassKind::BlurH { d } => { (self.kernel, self.step) = (*d as f32, vec2(ratio.x, 0.0)); 2.0 }
            FxPassKind::BlurV { d } => { (self.kernel, self.step) = (*d as f32, vec2(0.0, ratio.y)); 2.0 }
            FxPassKind::Shadow { offset, color } => {
                self.step = vec2(offset.x / self.src_scale.x, offset.y / self.src_scale.y);
                self.shadow_color = premultiplied(*color, 1.0);
                3.0
            }
        };
        let matrix = pass.pre.as_deref().or(pass.post.as_deref());
        self.filter_enabled = if matrix.is_some() { 1.0 } else { 0.0 };
        if let Some(matrix) = matrix {
            [self.filter_r, self.filter_g, self.filter_b, self.filter_a, self.filter_bias] = matrix.shader_rows();
        }
        self.draw_vars.set_texture(0, src);
        self.draw_vars.set_texture(1, content);
        self.new_draw_call(cx);
        self.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size: dvec2(px.0 as f64 / dpi, px.1 as f64 / dpi) });
    }
}

fn diameter(sigma: f64) -> u32 {
    let factor = 3.0 * (2.0 * std::f64::consts::PI).sqrt() / 4.0;
    (sigma * factor + 0.5).floor() as u32
}

pub(crate) fn box_d(sigma_dev: f32) -> u32 {
    if sigma_dev.is_finite() { diameter(f64::from(sigma_dev.max(0.0))) } else { 0 }
}

pub(crate) fn down_factor(sigma_dev: f32) -> (f64, f32) {
    let sigma = f64::from(sigma_dev.max(0.0).min(f32::MAX));
    let (mut scale, mut coarse) = (1.0, sigma);
    while diameter(coarse) > 32 {
        scale *= 2.0;
        let variance = sigma * sigma - (scale * scale - 1.0) / 12.0 - scale * scale / 6.0;
        coarse = variance.max(0.0).sqrt() / scale;
    }
    (scale, coarse as f32)
}

pub(crate) fn kernel_weight(n: i32, d: u32) -> f32 {
    let (n, d) = (i128::from(n), i128::from(d));
    let r = d / 2;
    if n.abs() > d - 1 + r { return 0.0; }
    let tri = |x| {
        if x <= -d { 0 } else if x <= 0 { (d + x) * (d + x + 1) / 2 }
        else if x < d { d * d - (d - x) * (d - x - 1) / 2 } else { d * d }
    };
    ((tri(n + r) - tri(n - r - 1)) as f64 / (d * d * (2 * r + 1)) as f64) as f32
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FxPassKind {
    Copy, Down, BlurH { d: u32 }, BlurV { d: u32 }, Shadow { offset: wt::Point, color: wt::Color },
}

#[derive(Debug, PartialEq)]
pub(crate) struct FxPass {
    pub kind: FxPassKind,
    /// A pass applies one matrix to what it writes: a `Copy` its `pre`, any other its `post`.
    pub pre: Option<Arc<ColorMatrix>>,
    pub post: Option<Arc<ColorMatrix>>,
    pub scale: (f64, f64),
    /// The stage this pass is of; a shadow is drawn behind what its stage's first pass reads.
    pub stage: usize,
}

impl FxPass {
    fn new(kind: FxPassKind, scale: (f64, f64)) -> Self {
        Self { kind, pre: None, post: None, scale, stage: usize::MAX }
    }
}

#[derive(Default, Debug, PartialEq)]
pub(crate) struct FxChain {
    pub passes: Vec<FxPass>,
    pub composite: Option<Arc<ColorMatrix>>,
    pub too_large: bool,
}

pub(crate) fn fx_passes(stages: &[FxStage], dpi: f32) -> FxChain {
    let mut chain = FxChain::default();
    fx_passes_into(stages, dpi, &mut chain);
    chain
}

pub(crate) fn fx_passes_into(stages: &[FxStage], dpi: f32, chain: &mut FxChain) {
    use FxPassKind::*;
    chain.passes.clear();
    chain.composite = None;
    chain.too_large = false;
    if let [FxStage::Matrix(matrix)] = stages {
        chain.composite = Some(matrix.clone());
        return;
    }
    for (index, stage) in stages.iter().enumerate() {
        // A shadow is drawn behind its input texel for texel, so a coarse input is resampled first.
        if matches!(stage, FxStage::DropShadow { .. }) && chain.passes.last().is_some_and(|pass| pass.scale != (1.0, 1.0)) {
            chain.passes.push(FxPass::new(Copy, (1.0, 1.0)));
        }
        let first = chain.passes.len();
        match stage {
            FxStage::Matrix(matrix) => {
                // The software reference applies a matrix at full resolution, after any resampling.
                let fits = |pass: &&mut FxPass| pass.pre.is_none() && pass.post.is_none() && pass.scale == (1.0, 1.0);
                if let Some(last) = chain.passes.last_mut().filter(fits) {
                    last.post = Some(matrix.clone());
                } else {
                    let mut pass = FxPass::new(Copy, (1.0, 1.0));
                    pass.pre = Some(matrix.clone());
                    chain.passes.push(pass);
                }
            }
            FxStage::Blur { sigma } | FxStage::DropShadow { sigma, .. } => {
                let (sx, x) = down_factor(sigma.width * dpi);
                let (sy, y) = down_factor(sigma.height * dpi);
                if sx > 4096.0 || sy > 4096.0 { chain.passes.clear(); chain.too_large = true; return; }
                let mut scale = (1.0, 1.0);
                while scale != (sx, sy) {
                    scale = (sx.min(scale.0 * 4.0), sy.min(scale.1 * 4.0));
                    chain.passes.push(FxPass::new(Down, scale));
                }
                let (dx, dy) = (box_d(x), box_d(y));
                debug_assert!([dx, dy].into_iter().all(|d| d <= 32 && (d == 0 || kernel_weight(0, d) > 0.0)),
                    "a planned blur must have a bounded kernel with a positive center tap");
                if dx > 1 { chain.passes.push(FxPass::new(BlurH { d: dx }, scale)); }
                if dy > 1 { chain.passes.push(FxPass::new(BlurV { d: dy }, scale)); }
                if let FxStage::DropShadow { offset, color, .. } = stage {
                    let offset = wt::Point::new(offset.x * dpi, offset.y * dpi);
                    chain.passes.push(FxPass::new(Shadow { offset, color: *color }, (1.0, 1.0)));
                }
            }
        }
        for pass in &mut chain.passes[first..] { pass.stage = index; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FxPassKind::*;

    #[test]
    fn filter_pass_lists_and_scales() {
        let m = Arc::new(ColorMatrix([0.0; 20]));
        let matrix = FxStage::Matrix(m.clone());
        let blur = |x, y| FxStage::Blur { sigma: wt::Size::new(x, y) };
        let build = |stages: &[FxStage]| fx_passes(stages, 2.0);
        let kinds = |chain: &FxChain| chain.passes.iter().map(|p| p.kind.clone()).collect::<Vec<_>>();
        let only = build(std::slice::from_ref(&matrix));
        assert_eq!((only.passes.len(), only.composite), (0, Some(m.clone())));
        let first = build(&[matrix.clone(), blur(1.0, 1.0)]);
        assert_eq!(kinds(&first), [Copy, BlurH { d: 4 }, BlurV { d: 4 }]);
        assert_eq!(first.passes[0].pre.as_ref(), Some(&m));
        let post = build(&[blur(1.0, 0.0), matrix.clone(), matrix]);
        assert_eq!(kinds(&post), [BlurH { d: 4 }, Copy]);
        assert_eq!((&post.passes[0].post, &post.passes[1].pre), (&Some(m.clone()), &Some(m)));
        let shadow = |sigma| FxStage::DropShadow { offset: wt::Point::new(1.0, -2.0), sigma, color: wt::Color::BLACK };
        let end = Shadow { offset: wt::Point::new(2.0, -4.0), color: wt::Color::BLACK };
        assert_eq!(kinds(&build(&[shadow(wt::Size::new(1.0, 1.0))])), [BlurH { d: 4 }, BlurV { d: 4 }, end.clone()]);
        assert_eq!(kinds(&build(&[shadow(wt::Size::ZERO)])), [end]);
        let reduced = build(&[blur(64.0, 16.0), blur(0.0, 1.0)]);
        assert_eq!(kinds(&reduced), [Down, Down, BlurH { d: 30 }, BlurV { d: 30 }, BlurV { d: 4 }]);
        assert_eq!(reduced.passes.iter().map(|p| p.scale).collect::<Vec<_>>(),
            [(4., 2.), (8., 2.), (8., 2.), (8., 2.), (1., 1.)]);
        let rejected = build(&[blur(1., 0.), blur(f32::MAX, 1.)]);
        assert!(rejected.too_large && rejected.passes.is_empty());
    }

    /// The three windows of the software reference's triple box (`blur` in the paint crate's
    /// `software_fx.rs`, which has the twin of this test against the same closed form): a box of
    /// `d` three times, an even one first a pixel left, then a pixel right, then `d + 1` wide.
    #[test]
    fn kernel_weights_match_software_blur() {
        for d in 2..=33u32 {
            let (half, even) = ((d / 2) as i64, d % 2 == 0);
            let edge = (d - 1 + d / 2) as i64;
            let mut line: Vec<f64> = (-edge..=edge).map(|n| if n == 0 { 1.0 } else { 0.0 }).collect();
            for pass in 0..3 {
                let left = if even && pass == 1 { half - 1 } else { half };
                let right = if even && pass == 0 { half - 1 } else { half };
                let div = if even && pass == 2 { d + 1 } else { d };
                line = (0..line.len() as i64).map(|i| {
                    (i - left..=i + right).filter_map(|k| line.get(usize::try_from(k).ok()?)).sum::<f64>() / f64::from(div)
                }).collect();
            }
            for (i, got) in line.iter().enumerate() {
                let n = i as i64 - edge;
                assert!((f64::from(kernel_weight(n as i32, d)) - got).abs() < 1e-7, "d={d} n={n}: {got}");
            }
        }
    }

    #[test]
    fn kernel_mass_and_minimal_downsampling() {
        for d in 2..=33 {
            let edge = (d - 1 + d / 2) as i32;
            let mass: f64 = (-edge..=edge).map(|n| f64::from(kernel_weight(n, d))).sum();
            assert!((mass - 1.).abs() < 1e-6 && kernel_weight(edge + 1, d) == 0., "d={d}");
        }
        for sigma in [0., 1., 17., 18., 128., 2f32.powi(36), f32::MAX] {
            let (s, coarse) = down_factor(sigma);
            assert_eq!(s.log2().fract(), 0.);
            assert!(box_d(coarse) <= 32);
            if s > 1. {
                let prev = s / 2.;
                let variance = f64::from(sigma).powi(2) - (prev * prev - 1.) / 12. - prev * prev / 6.;
                assert!(diameter(if prev == 1. { f64::from(sigma) } else { variance.sqrt() / prev }) > 32);
            }
        }
        assert_eq!((box_d(f32::INFINITY), box_d(f32::MAX)), (0, u32::MAX));
    }
}
