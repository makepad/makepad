//! The multi-view PatchMatch kernels (`kernels/splash/geometry.splash`) and the
//! Hunyuan3D-Paint extras (`kernels/splash/paint_extras.splash`), compiled from Splash
//! into the CUDA primary context, with the arguments and return codes of the C++
//! launchers they replaced: 0 for empty work, 1 for an invalid shape, 900 for a kernel
//! not yet loaded while the stream captures a graph (see [`preload_geom_paint`]), and
//! the CUDA error of anything else. The module needs only the driver (`libcuda`).
#![allow(clippy::missing_safety_doc, clippy::too_many_arguments)]

use crate::geometry_ops::{GeometryCamera, GeometryParams, GeometrySweep};
use crate::ptx_driver::PtxArgs;
use crate::splash_llm::KernelKey;
use crate::splash_train::{aligned16, blocks, go, Args, KernelSet};
use crate::{cudaError_t, cudaStream_t};

pub const GEOM_PAINT_SPLASH_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/geometry.splash", include_str!("../kernels/splash/geometry.splash")),
    ("kernels/splash/paint_extras.splash", include_str!("../kernels/splash/paint_extras.splash")),
];

static GEOM_PAINT: KernelSet = KernelSet::new(GEOM_PAINT_SPLASH_SOURCES, "geometry/paint");

/// The largest head dimension the attention kernels take (four values per lane).
pub const PAINT_MAX_HEAD_DIM: u32 = 128;

fn key(name: &'static str, constants: &[(&'static str, u32)]) -> KernelKey {
    KernelKey::new(name, constants)
}

// ---- PatchMatch -----------------------------------------------------------------------

const GEOMETRY_THREADS: u64 = 128;

fn geometry_args<'a>(
    args: PtxArgs<'a>, images: *const f32, cameras: *const GeometryCamera, p: &GeometryParams, map: *mut f32,
    count: u64,
) -> (PtxArgs<'a>, u32) {
    // A grid-stride loop over at most 65535 workgroups, as the C++ launcher ran.
    let grid = count.div_ceil(GEOMETRY_THREADS).min(65535) as u32;
    let args = args.ptr("images", images).ptr("cameras", cameras.cast::<u32>()).ptr("map", map.cast_const())
        .u64("seed", p.seed).u32("radius", p.radius).u32("step", p.step).u32("top_k", p.top_k)
        .u32("sources", p.sources).f32("sigma_spatial", p.sigma_spatial).f32("sigma_color", p.sigma_color)
        .f32("depth_min", p.depth_min).f32("depth_max", p.depth_max).u64("count", count)
        .u64("threads", u64::from(grid) * GEOMETRY_THREADS);
    (args, grid)
}

fn geometry_ok(images: *const f32, cameras: *const GeometryCamera, map: *mut f32) -> bool {
    !images.is_null() && !cameras.is_null() && !map.is_null()
}

/// Random (or `initial != 0`: the map's own) hypotheses and their costs, per
/// reference pixel. `map` holds [depth, nx, ny, nz, cost] per pixel.
pub unsafe fn geometry_init(
    images: *const f32, cameras: *const GeometryCamera, params: GeometryParams, map: *mut f32, initial: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    let count = u64::from(params.width) * u64::from(params.height);
    if count == 0 {
        return 0;
    }
    if !geometry_ok(images, cameras, map) {
        return 1;
    }
    GEOM_PAINT.run(key("geometry_init", &[]), stream, |module| {
        let (args, grid) = geometry_args(module.args(), images, cameras, &params, map, count);
        go(module, &args.u32("initial", initial), [grid, 1, 1], stream)
    })
}

/// One red (`colour` 0) or black (1) checkerboard sweep: propagation, then refinement.
pub unsafe fn geometry_sweep(
    images: *const f32, cameras: *const GeometryCamera, params: GeometryParams, map: *mut f32, sweep: GeometrySweep,
    stream: cudaStream_t,
) -> cudaError_t {
    let count = u64::from(params.width).div_ceil(2) * u64::from(params.height);
    if count == 0 {
        return 0;
    }
    if !geometry_ok(images, cameras, map) {
        return 1;
    }
    GEOM_PAINT.run(key("geometry_sweep", &[]), stream, |module| {
        let (args, grid) = geometry_args(module.args(), images, cameras, &params, map, count);
        let args = args.u64("iteration", sweep.iteration).u32("colour", sweep.colour).f32("scale", sweep.scale);
        go(module, &args, [grid, 1, 1], stream)
    })
}

// ---- paint extras -----------------------------------------------------------------------

/// Grid (y, z) for `n` rows of 65535 per y.
fn rows_yz(n: u32) -> (u32, u32) {
    (n.min(65535), n.div_ceil(65535))
}

/// [rows, cols] -> [cols, rows].
pub unsafe fn paint_transpose_f32(input: *const f32, output: *mut f32, rows: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    if rows == 0 || cols == 0 {
        return 0;
    }
    if input.is_null() || output.is_null() {
        return 1;
    }
    GEOM_PAINT.run(key("paint_transpose_f32", &[]), stream, |module| {
        let args = module.args().ptr("input", input).ptr("output", output.cast_const()).u32("rows", rows).u32("cols", cols);
        let (gy, gz) = rows_yz(rows.div_ceil(32));
        go(module, &args, [cols.div_ceil(32), gy, gz], stream)
    })
}

/// output = input * scale over n values.
pub unsafe fn paint_scale_f32(input: *const f32, output: *mut f32, scale: f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return 0;
    }
    if input.is_null() || output.is_null() {
        return 1;
    }
    let v4 = n % 4 == 0 && aligned16(&[input, output.cast_const()]);
    let units = if v4 { n / 4 } else { n };
    GEOM_PAINT.run(key("paint_scale_f32", &[("v4", u32::from(v4))]), stream, |module| {
        let args = module.args().ptr("input", input).ptr("input4", input).ptr("output", output.cast_const())
            .ptr("output4", output.cast_const()).u32("n", units).f32("scale", scale);
        go(module, &args, [blocks(units as usize, 256), 1, 1], stream)
    })
}

/// 3-axis voxel RoPE over [seq, hidden] tokens with positions xyz [seq, 3].
pub unsafe fn paint_pose_rope_f32(
    x: *const f32, xyz: *const u32, out: *mut f32, seq: u32, hidden: u32, heads: u32, voxel_res: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if seq == 0 || hidden == 0 || heads == 0 {
        return 0;
    }
    if hidden % heads != 0 || (hidden / heads) % 2 != 0 || x.is_null() || xyz.is_null() || out.is_null() {
        return 1;
    }
    let head_dim = hidden / heads;
    GEOM_PAINT.run(key("paint_pose_rope_f32", &[]), stream, |module| {
        let args = module.args().ptr("x", x).ptr("xyz", xyz).ptr("out", out.cast_const()).u32("seq", seq)
            .u32("hidden", hidden).u32("head_dim", head_dim).div("pairs", head_dim / 2).u32("voxel_res", voxel_res);
        let (gy, gz) = rows_yz(seq);
        go(module, &args, [(hidden / 2).div_ceil(128), gy, gz], stream)
    })
}

fn heads_copy(
    unpack: u32, input: *const f32, output: *mut f32, batch: u32, seq: u32, heads: u32, head_dim: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    let hidden = heads as usize * head_dim as usize;
    let per_item = seq as usize * hidden;
    if batch == 0 || per_item == 0 {
        return 0;
    }
    if input.is_null() || output.is_null() || per_item > crate::splash_train::LAUNCH_ELEMENTS {
        return 1;
    }
    let v4 = head_dim % 4 == 0 && aligned16(&[input, output.cast_const()]);
    let w = if v4 { 4 } else { 1 };
    GEOM_PAINT.run(key("paint_heads_f32", &[("v4", u32::from(v4)), ("unpack", unpack)]), stream, |module| {
        // Each item's block is contiguous on both sides: launches split on items.
        for (b0, nb) in crate::splash_train::row_chunks(batch as usize, per_item)? {
            let at = b0 * per_item;
            let (i, o) = unsafe { (input.add(at), output.add(at).cast_const()) };
            let units = nb * per_item / w;
            let args = module.args().ptr("input", i).ptr("input4", i).ptr("output", o).ptr("output4", o)
                .u32("n", units as u32).div("hidden", (hidden / w) as u32).div("hd", head_dim / w as u32)
                .div("seq", seq).u32("heads", heads);
            go(module, &args, [blocks(units, 256), 1, 1], stream)?;
        }
        Ok(())
    })
}

/// [batch * seq, heads * head_dim] -> [batch * heads * seq, head_dim].
pub unsafe fn paint_pack_heads_f32(
    input: *const f32, output: *mut f32, batch: u32, seq: u32, heads: u32, head_dim: u32, stream: cudaStream_t,
) -> cudaError_t {
    heads_copy(0, input, output, batch, seq, heads, head_dim, stream)
}

/// [batch * heads * seq, head_dim] -> [batch * seq, heads * head_dim].
pub unsafe fn paint_unpack_heads_f32(
    input: *const f32, output: *mut f32, batch: u32, seq: u32, heads: u32, head_dim: u32, stream: cudaStream_t,
) -> cudaError_t {
    heads_copy(1, input, output, batch, seq, heads, head_dim, stream)
}

/// GroupNorm over `batch` planar images packed as [channels, batch * width * height]:
/// statistics (mean, 1 / sqrt(var + eps)) per (image, group) into `stats` [batch *
/// groups, 2], then the affine normalisation into `output`.
pub unsafe fn paint_gn_batched_f32(
    input: *const f32, gamma: *const f32, beta: *const f32, stats: *mut f32, output: *mut f32, width: u32,
    height: u32, channels: u32, groups: u32, batch: u32, eps: f32, stream: cudaStream_t,
) -> cudaError_t {
    if batch == 0 || width == 0 || height == 0 || channels == 0 || groups == 0 {
        return 0;
    }
    let plane = width as u64 * height as u64;
    if channels % groups != 0 || plane > u64::from(u32::MAX) || batch > 65535 || groups > i32::MAX as u32 {
        return 1;
    }
    if [input, gamma, beta, stats.cast_const(), output.cast_const()].iter().any(|p| p.is_null()) {
        return 1;
    }
    let plane = plane as u32;
    let cpg = channels / groups;
    let v4 = plane % 4 == 0 && aligned16(&[input, output.cast_const()]);
    let count = f64::from(cpg) * f64::from(plane);
    let count_hi = count as f32;
    let count_lo = (count - f64::from(count_hi)) as f32;
    let status = GEOM_PAINT.run(key("paint_gn_stats_f32", &[("v4", u32::from(v4))]), stream, |module| {
        let args = module.args().ptr("input", input).ptr("input4", input).ptr("stats", stats.cast_const())
            .u32("plane", plane).u32("cpg", cpg).u32("groups", groups).u32("batch", batch)
            .f32("count_hi", count_hi).f32("count_lo", count_lo).f32("eps", eps);
        go(module, &args, [groups, batch, 1], stream)
    });
    if status != 0 {
        return status;
    }
    GEOM_PAINT.run(key("paint_gn_apply_f32", &[("v4", u32::from(v4))]), stream, |module| {
        let units = if v4 { plane / 4 } else { plane };
        // Launches of whole groups, at most 65535 channels each.
        let step = (65535 / cpg).max(1) * cpg;
        let per_channel = batch as usize * plane as usize;
        let mut c0 = 0;
        while c0 < channels {
            let nc = step.min(channels - c0);
            let at = c0 as usize * per_channel;
            let (i, o) = unsafe { (input.add(at), output.add(at).cast_const()) };
            let args = unsafe {
                module.args().ptr("gamma", gamma.add(c0 as usize)).ptr("beta", beta.add(c0 as usize))
                    .ptr("stats", stats.add(2 * (c0 / cpg) as usize).cast_const())
            }
            .ptr("input", i).ptr("input4", i).ptr("output", o).ptr("output4", o).u32("plane", plane).u32("cpg", cpg)
            .u32("groups", groups).u32("batch", batch);
            go(module, &args, [units.div_ceil(256), batch, nc], stream)?;
            c0 += nc;
        }
        Ok(())
    })
}

fn attn_ok(hidden: u32, heads: u32) -> bool {
    hidden % heads == 0 && hidden / heads <= PAINT_MAX_HEAD_DIM
}

/// Reference attention with V = cat(v_alb, v_mr) viewed as [heads, 2 * head_dim]:
/// the two halves of each output head into o_alb and o_mr.
pub unsafe fn paint_ref_attn_wide_v_f32(
    q: *const f32, k: *const f32, v_alb: *const f32, v_mr: *const f32, o_alb: *mut f32, o_mr: *mut f32, q_len: u32,
    kv_len: u32, hidden: u32, heads: u32, scale: f32, stream: cudaStream_t,
) -> cudaError_t {
    if q_len == 0 || kv_len == 0 || heads == 0 || hidden == 0 {
        return 0;
    }
    if !attn_ok(hidden, heads) || heads > 65535 {
        return 1;
    }
    if [q, k, v_alb, v_mr, o_alb.cast_const(), o_mr.cast_const()].iter().any(|p| p.is_null()) {
        return 1;
    }
    GEOM_PAINT.run(key("paint_ref_attn_wide_v_f32", &[]), stream, |module| {
        let args = module.args().ptr("q", q).ptr("k", k).ptr("v_alb", v_alb).ptr("v_mr", v_mr)
            .ptr("o_alb", o_alb.cast_const()).ptr("o_mr", o_mr.cast_const()).u32("q_len", q_len).u32("kv_len", kv_len)
            .u32("hidden", hidden).u32("head_dim", hidden / heads).f32("scale", scale);
        go(module, &args, [q_len.div_ceil(4), heads, 1], stream)
    })
}

/// Self-attention over `batch` independent sequences packed as [batch * seq, hidden].
pub unsafe fn paint_attn_batched_self_f32(
    q: *const f32, k: *const f32, v: *const f32, out: *mut f32, batch: u32, seq: u32, hidden: u32, heads: u32,
    scale: f32, stream: cudaStream_t,
) -> cudaError_t {
    if batch == 0 || seq == 0 || heads == 0 || hidden == 0 {
        return 0;
    }
    if !attn_ok(hidden, heads) || heads > 65535 || batch > 65535 {
        return 1;
    }
    if [q, k, v, out.cast_const()].iter().any(|p| p.is_null()) {
        return 1;
    }
    GEOM_PAINT.run(key("paint_attn_batched_self_f32", &[]), stream, |module| {
        let args = module.args().ptr("q", q).ptr("k", k).ptr("v", v).ptr("out", out.cast_const()).u32("seq", seq)
            .u32("hidden", hidden).u32("head_dim", hidden / heads).f32("scale", scale);
        go(module, &args, [seq.div_ceil(4), heads, batch], stream)
    })
}

// ---- preloading ----------------------------------------------------------------------

/// Every specialization the entry points launch.
pub fn geom_paint_kernel_variants() -> Vec<KernelKey> {
    let mut keys = vec![
        key("geometry_init", &[]),
        key("geometry_sweep", &[]),
        key("paint_transpose_f32", &[]),
        key("paint_pose_rope_f32", &[]),
        key("paint_ref_attn_wide_v_f32", &[]),
        key("paint_attn_batched_self_f32", &[]),
    ];
    for v4 in 0..2 {
        keys.push(key("paint_scale_f32", &[("v4", v4)]));
        keys.push(key("paint_gn_stats_f32", &[("v4", v4)]));
        keys.push(key("paint_gn_apply_f32", &[("v4", v4)]));
        for unpack in 0..2 {
            keys.push(key("paint_heads_f32", &[("v4", v4), ("unpack", unpack)]));
        }
    }
    keys
}

/// Compiles and loads every geometry and paint kernel variant on device `ordinal`.
pub fn preload_geom_paint(ordinal: i32) -> Result<(), String> {
    GEOM_PAINT.preload(ordinal, geom_paint_kernel_variants())
}
