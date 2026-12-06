//! Diffusion, upscaler and vision kernels compiled from Splash into the CUDA
//! primary context: planar convolutions and im2col, double-single GroupNorm,
//! gathers and layout ops, RealESRGAN, BiRefNet and SAM3 helpers, and the
//! row softmaxes. Each entry point keeps the signature and the return codes of
//! the CUDA C function it replaces, without the `makepad_cuda_` prefix.
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxArgs, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::{cudaError_t, cudaStream_t};
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

pub const DIFF_VISION_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/diff_spatial.splash", include_str!("../kernels/splash/diff_spatial.splash")),
    ("kernels/splash/diff_vision_softmax.splash", include_str!("../kernels/splash/diff_vision_softmax.splash")),
];

thread_local! {
    static COMPILER: RefCell<Option<Library>> = const { RefCell::new(None) };
}

type Constants = &'static [(&'static str, u32)];
type ModuleKey = (&'static str, Constants);
struct DeviceCache {
    device: Arc<PtxDevice>,
    modules: Mutex<HashMap<ModuleKey, Arc<PtxModule>>>,
}

fn device(ordinal: i32) -> Result<Arc<DeviceCache>, String> {
    static DEVICES: OnceLock<Mutex<HashMap<i32, Arc<DeviceCache>>>> = OnceLock::new();
    let mut devices = DEVICES.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
    Ok(match devices.entry(ordinal) {
        Entry::Occupied(entry) => entry.get().clone(),
        Entry::Vacant(entry) => entry
            .insert(Arc::new(DeviceCache { device: PtxDevice::primary(ordinal)?, modules: Mutex::default() }))
            .clone(),
    })
}

impl DeviceCache {
    fn module(&self, name: &'static str, constants: Constants, stream: cudaStream_t) -> Result<Arc<PtxModule>, String> {
        let key = (name, constants);
        let cache = || self.modules.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(module) = cache().get(&key).cloned() {
            return Ok(module);
        }
        let capturing = match stream_is_capturing(stream) {
            Err(error) if error.starts_with("cuStreamIsCapturing: CUDA 201 ") => {
                self.device.make_current()?;
                stream_is_capturing(stream)?
            }
            other => other?,
        };
        if capturing {
            return Err(format!(
                "CUDA 900 {name}: missing PTX module during CUDA graph capture; preload the kernel before capture"
            ));
        }
        let compiled = COMPILER.with_borrow_mut(|compiler| {
            if compiler.is_none() {
                *compiler = Some(Library::new(DIFF_VISION_SOURCES)?);
            }
            compiler.as_mut().unwrap().compile_constants(name, self.device.arch, constants)
        })?;
        let module = Arc::new(self.device.load_ptx(name, &compiled)?);
        Ok(cache().entry(key).or_insert(module).clone())
    }
}

fn status(result: Result<(), String>) -> cudaError_t {
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Splash CUDA diffusion/vision: {error}");
            error.split_once("CUDA ").and_then(|(_, s)| s.split_whitespace().next()?.parse().ok()).unwrap_or(999)
        }
    }
}

/// cudaErrorInvalidValue, the legacy functions' answer to invalid shapes.
const INVALID: cudaError_t = 1;
const OFF: Constants = &[];
const VEC4: [Constants; 2] = [&[("vec4", 0)], &[("vec4", 1)]];
const CONV: [&str; 3] = ["diff_conv3x3_s1", "diff_conv3x3_s2", "diff_conv2d_direct"];
const PAIR: [Constants; 2] = [&[("pair", 0)], &[("pair", 1)]];
/// Upsample: scalar, then two inputs per thread (two coalesced float4 stores) at 32 to 256 threads.
const UPSAMPLE: [Constants; 5] = [
    &[("vec", 0)], &[("vec", 1), ("workgroup_size", 32)], &[("vec", 1), ("workgroup_size", 64)],
    &[("vec", 1), ("workgroup_size", 128)], &[("vec", 1), ("workgroup_size", 256)],
];
const ROWS_GATHER: [Constants; 4] = [
    &[("has_colblock", 0), ("vec4", 0)], &[("has_colblock", 0), ("vec4", 1)],
    &[("has_colblock", 1), ("vec4", 0)], &[("has_colblock", 1), ("vec4", 1)],
];
const GATHER27: [Constants; 3] = [&[("width", 1)], &[("width", 2)], &[("width", 4)]];
const ELEM: [Constants; 4] =
    [&[("op", 0), ("vec4", 0)], &[("op", 0), ("vec4", 1)], &[("op", 1), ("vec4", 0)], &[("op", 1), ("vec4", 1)]];
const BIAS_LRELU: [Constants; 4] =
    [&[("f16", 0), ("vec4", 0)], &[("f16", 0), ("vec4", 1)], &[("f16", 1), ("vec4", 0)], &[("f16", 1), ("vec4", 1)]];
const SPINE: [Constants; 16] = [
    &[("delta16", 0), ("has_bias", 0), ("has_dst16", 0), ("vec4", 0)],
    &[("delta16", 0), ("has_bias", 0), ("has_dst16", 0), ("vec4", 1)],
    &[("delta16", 0), ("has_bias", 0), ("has_dst16", 1), ("vec4", 0)],
    &[("delta16", 0), ("has_bias", 0), ("has_dst16", 1), ("vec4", 1)],
    &[("delta16", 0), ("has_bias", 1), ("has_dst16", 0), ("vec4", 0)],
    &[("delta16", 0), ("has_bias", 1), ("has_dst16", 0), ("vec4", 1)],
    &[("delta16", 0), ("has_bias", 1), ("has_dst16", 1), ("vec4", 0)],
    &[("delta16", 0), ("has_bias", 1), ("has_dst16", 1), ("vec4", 1)],
    &[("delta16", 1), ("has_bias", 0), ("has_dst16", 0), ("vec4", 0)],
    &[("delta16", 1), ("has_bias", 0), ("has_dst16", 0), ("vec4", 1)],
    &[("delta16", 1), ("has_bias", 0), ("has_dst16", 1), ("vec4", 0)],
    &[("delta16", 1), ("has_bias", 0), ("has_dst16", 1), ("vec4", 1)],
    &[("delta16", 1), ("has_bias", 1), ("has_dst16", 0), ("vec4", 0)],
    &[("delta16", 1), ("has_bias", 1), ("has_dst16", 0), ("vec4", 1)],
    &[("delta16", 1), ("has_bias", 1), ("has_dst16", 1), ("vec4", 0)],
    &[("delta16", 1), ("has_bias", 1), ("has_dst16", 1), ("vec4", 1)],
];
const RESIZE: [Constants; 4] = [
    &[("align_corners", 0), ("vec4", 0)], &[("align_corners", 0), ("vec4", 1)],
    &[("align_corners", 1), ("vec4", 0)], &[("align_corners", 1), ("vec4", 1)],
];
const SWIN: [Constants; 4] = [
    &[("has_regions", 0), ("vec4", 0)], &[("has_regions", 0), ("vec4", 1)],
    &[("has_regions", 1), ("vec4", 0)], &[("has_regions", 1), ("vec4", 1)],
];
const SOFTCAP: [Constants; 4] = [
    &[("has_mask", 0), ("vec4", 0)], &[("has_mask", 0), ("vec4", 1)],
    &[("has_mask", 1), ("vec4", 0)], &[("has_mask", 1), ("vec4", 1)],
];
/// Row softmax variants by (mode, 1024-wide, keys cached per thread: 0 streams).
const SOFTMAX: [[[Constants; 5]; 2]; 3] = [
    [
        [&[("mode", 0), ("workgroup_size", 256), ("cached", 0)], &[("mode", 0), ("workgroup_size", 256), ("cached", 1)], &[("mode", 0), ("workgroup_size", 256), ("cached", 2)], &[("mode", 0), ("workgroup_size", 256), ("cached", 3)], &[("mode", 0), ("workgroup_size", 256), ("cached", 4)]],
        [&[("mode", 0), ("workgroup_size", 1024), ("cached", 0)], &[("mode", 0), ("workgroup_size", 1024), ("cached", 1)], &[("mode", 0), ("workgroup_size", 1024), ("cached", 2)], &[("mode", 0), ("workgroup_size", 1024), ("cached", 3)], &[("mode", 0), ("workgroup_size", 1024), ("cached", 4)]],
    ],
    [
        [&[("mode", 1), ("workgroup_size", 256), ("cached", 0)], &[("mode", 1), ("workgroup_size", 256), ("cached", 1)], &[("mode", 1), ("workgroup_size", 256), ("cached", 2)], &[("mode", 1), ("workgroup_size", 256), ("cached", 3)], &[("mode", 1), ("workgroup_size", 256), ("cached", 4)]],
        [&[("mode", 1), ("workgroup_size", 1024), ("cached", 0)], &[("mode", 1), ("workgroup_size", 1024), ("cached", 1)], &[("mode", 1), ("workgroup_size", 1024), ("cached", 2)], &[("mode", 1), ("workgroup_size", 1024), ("cached", 3)], &[("mode", 1), ("workgroup_size", 1024), ("cached", 4)]],
    ],
    [
        [&[("mode", 2), ("workgroup_size", 256), ("cached", 0)], &[("mode", 2), ("workgroup_size", 256), ("cached", 1)], &[("mode", 2), ("workgroup_size", 256), ("cached", 2)], &[("mode", 2), ("workgroup_size", 256), ("cached", 3)], &[("mode", 2), ("workgroup_size", 256), ("cached", 4)]],
        [&[("mode", 2), ("workgroup_size", 1024), ("cached", 0)], &[("mode", 2), ("workgroup_size", 1024), ("cached", 1)], &[("mode", 2), ("workgroup_size", 1024), ("cached", 2)], &[("mode", 2), ("workgroup_size", 1024), ("cached", 3)], &[("mode", 2), ("workgroup_size", 1024), ("cached", 4)]],
    ],
];

/// Every (kernel, constants) variant the entry points can launch.
pub fn diff_vision_variants() -> Vec<(&'static str, Constants)> {
    let mut all: Vec<(&'static str, Constants)> = CONV.iter().map(|&n| (n, OFF)).collect();
    all.extend(PAIR.iter().map(|&c| ("diff_im2col_f16", c)));
    all.extend(PAIR.iter().map(|&c| ("diff_birefnet_deform_im2col", c)));
    for name in ["diff_gn_stats", "diff_gn_partials", "diff_gn_apply", "diff_birefnet_relu",
        "diff_birefnet_global_avg_pool", "diff_esrgan_quantize_rgb8", "diff_beam_reorder_append", "diff_gather_cols"] {
        all.extend(VEC4.iter().map(|&c| (name, c)));
    }
    all.extend(UPSAMPLE.iter().map(|&c| ("diff_upsample2x", c)));
    all.extend(ROWS_GATHER.iter().map(|&c| ("diff_gather_rows_colblock", c)));
    all.extend(GATHER27.iter().map(|&c| ("diff_gather27_f16", c)));
    all.extend(ELEM.iter().map(|&c| ("diff_esrgan_elem", c)));
    all.extend(ELEM.iter().map(|&c| ("diff_birefnet_plane_op", c)));
    all.extend(BIAS_LRELU.iter().map(|&c| ("diff_esrgan_bias_lrelu", c)));
    all.extend(SPINE.iter().map(|&c| ("diff_esrgan_spine_axpb", c)));
    all.extend(RESIZE.iter().map(|&c| ("diff_birefnet_resize", c)));
    all.extend(SWIN.iter().map(|&c| ("diff_birefnet_swin", c)));
    all.extend(SOFTCAP.iter().map(|&c| ("diff_softcap_addmask", c)));
    all.extend(SOFTMAX.iter().flatten().flatten().map(|&c| ("diff_softmax_rows", c)));
    for name in ["diff_gn_combine", "diff_pixel_shuffle", "diff_birefnet_tokens_to_planar",
        "diff_birefnet_image_to_patches", "diff_sam3_sine_embed",
        "diff_sam3_rpb_axial", "diff_sam3_refine_boxes", "diff_rpb_expand"] {
        all.push((name, OFF));
    }
    all
}

/// Loads every variant on `ordinal`, so that a CUDA graph capture finds them
/// all resident (a capture cannot load modules).
pub fn preload_diff_vision(ordinal: i32) -> Result<(), String> {
    let cache = device(ordinal)?;
    for (name, constants) in diff_vision_variants() {
        cache.module(name, constants, std::ptr::null_mut())?;
    }
    Ok(())
}

fn launch(
    name: &'static str,
    constants: Constants,
    grid: [u32; 3],
    stream: cudaStream_t,
    args: impl for<'a> FnOnce(PtxArgs<'a>) -> PtxArgs<'a>,
) -> Result<(), String> {
    let cache = device(current_device_ordinal()?)?;
    let module = cache.module(name, constants, stream)?;
    let args = args(module.args());
    unsafe { module.launch(&args, grid, stream) }
}

/// A grid of `x` workgroups per row for `rows` rows: grid y and z hold the row
/// (y + 65535 z) so no kernel divides by a 64-bit count; the kernels skip rows
/// past `rows`.
fn rows_grid(x: u32, rows: u32) -> [u32; 3] {
    [x, rows.min(65535), rows.div_ceil(65535)]
}

fn groups(n: u64, per: u64) -> u32 {
    n.div_ceil(per) as u32
}

fn addr<T>(p: *const T) -> u64 {
    p as u64
}

/// Every address aligned to `bytes`.
fn aligned(bytes: u64, ptrs: &[u64]) -> bool {
    ptrs.iter().all(|p| p % bytes == 0)
}

/// A non-null address for an absent optional buffer the kernel never reads.
fn or_dummy(p: u64, fallback: u64) -> u64 {
    if p == 0 { fallback } else { p }
}

#[allow(clippy::too_many_arguments)]
fn conv(
    input: u64, weights: u64, bias: u64, output: u64, dims: [u32; 6], kernel: [u32; 2], pad: [u32; 2],
    stride: [u32; 2], stream: cudaStream_t,
) -> Result<(), String> {
    let [in_width, in_height, out_width, out_height, in_channels, out_channels] = dims;
    let three = kernel == [3, 3];
    let (name, grid) = match (three, stride) {
        (true, [1, 1]) => (CONV[0], [out_width.div_ceil(16), out_height.div_ceil(16), out_channels.div_ceil(4)]),
        (true, [2, 2]) => (CONV[1], [out_width.div_ceil(16), out_height.div_ceil(16), out_channels.div_ceil(4)]),
        _ => (CONV[2], [out_width.div_ceil(16), out_height.div_ceil(16), out_channels]),
    };
    launch(name, OFF, grid, stream, |a| {
        a.buffer("input", input).buffer("weights", weights).buffer("bias", bias).buffer("output", output)
            .u32("in_width", in_width).u32("in_height", in_height).u32("out_width", out_width)
            .u32("out_height", out_height).u32("in_channels", in_channels).u32("out_channels", out_channels)
            .u32("kw", kernel[0]).u32("kh", kernel[1]).u32("pad_x", pad[0]).u32("pad_y", pad[1])
            .u32("stride_x", stride[0]).u32("stride_y", stride[1])
    })
}

pub unsafe fn conv2d_planar_f32(
    input: *const f32, weights: *const f32, bias: *const f32, output: *mut f32, width: u32, height: u32,
    in_channels: u32, out_channels: u32, kw: u32, kh: u32, pad_x: u32, pad_y: u32, stream: cudaStream_t,
) -> cudaError_t {
    if width == 0 || height == 0 || out_channels == 0 {
        return 0;
    }
    let dims = [width, height, width, height, in_channels, out_channels];
    status(conv(addr(input), addr(weights), addr(bias), addr(output), dims, [kw, kh], [pad_x, pad_y], [1, 1], stream))
}

pub unsafe fn conv2d_planar_strided_f32(
    input: *const f32, weights: *const f32, bias: *const f32, output: *mut f32, in_width: u32, in_height: u32,
    out_width: u32, out_height: u32, in_channels: u32, out_channels: u32, kw: u32, kh: u32, pad_x: u32,
    pad_y: u32, stride_x: u32, stride_y: u32, stream: cudaStream_t,
) -> cudaError_t {
    if out_width == 0 || out_height == 0 || out_channels == 0 {
        return 0;
    }
    if stride_x == 0 || stride_y == 0 {
        return INVALID;
    }
    let dims = [in_width, in_height, out_width, out_height, in_channels, out_channels];
    let (pad, stride) = ([pad_x, pad_y], [stride_x, stride_y]);
    status(conv(addr(input), addr(weights), addr(bias), addr(output), dims, [kw, kh], pad, stride, stream))
}

pub unsafe fn im2col_planar_f32_to_f16(
    input: *const f32, output: *mut u16, width: u32, height: u32, kw: u32, kh: u32, pad_x: u32, pad_y: u32,
    p0: u32, m_chunk: u32, k_total: u32, stream: cudaStream_t,
) -> cudaError_t {
    if m_chunk == 0 || k_total == 0 {
        return 0;
    }
    let pair = m_chunk % 2 == 0 && aligned(4, &[addr(output)]);
    let x = if pair { groups(m_chunk as u64 / 2, 256) } else { groups(m_chunk as u64, 256) };
    status(launch("diff_im2col_f16", PAIR[pair as usize], rows_grid(x, k_total), stream, |a| {
        a.buffer("input", addr(input)).buffer("out16", addr(output)).buffer("out32", addr(output))
            .u32("width", width).u32("height", height).u32("kw", kw).u32("kh", kh).u32("pad_x", pad_x)
            .u32("pad_y", pad_y).u32("p0", p0).u32("m_chunk", m_chunk).u32("rows", k_total)
    }))
}

/// The element count of a group split for the double-single kernels: the
/// count as hi * 2^24 + lo, both exact in f32.
fn count_parts(n: u64) -> (u32, u32) {
    ((n >> 24) as u32, (n & 0xff_ffff) as u32)
}

fn gn_apply(
    input: u64, gamma: u64, beta: u64, stats: u64, output: u64, plane: u32, channels: u32, cpg: u32,
    stream: cudaStream_t,
) -> Result<(), String> {
    let vec4 = plane % 4 == 0 && aligned(16, &[input, output]);
    let x = groups(if vec4 { plane / 4 } else { plane } as u64, 256);
    launch("diff_gn_apply", VEC4[vec4 as usize], rows_grid(x, channels), stream, |a| {
        a.buffer("input", input).buffer("input4", input).buffer("gamma", gamma).buffer("beta", beta)
            .buffer("stats", stats).buffer("output", output).buffer("output4", output).u32("plane", plane)
            .u32("channels_per_group", cpg).u32("rows", channels)
    })
}

pub unsafe fn group_norm_planar_f32(
    input: *const f32, gamma: *const f32, beta: *const f32, stats: *mut f32, output: *mut f32, width: u32,
    height: u32, channels: u32, groups_: u32, eps: f32, stream: cudaStream_t,
) -> cudaError_t {
    if width == 0 || height == 0 || channels == 0 || groups_ == 0 {
        return 0;
    }
    if channels % groups_ != 0 {
        return INVALID;
    }
    let plane = width.wrapping_mul(height);
    let cpg = channels / groups_;
    let elems = plane as u64 * cpg as u64;
    let (hi, lo) = count_parts(elems);
    let vec4 = elems % 4 == 0 && aligned(16, &[addr(input)]);
    status((|| {
        launch("diff_gn_stats", VEC4[vec4 as usize], [groups_, 1, 1], stream, |a| {
            a.buffer("input", addr(input)).buffer("input4", addr(input)).buffer("stats", addr(stats))
                .u64("group_elems", elems).u32("count_hi", hi).u32("count_lo", lo).f32("eps", eps)
        })?;
        gn_apply(addr(input), addr(gamma), addr(beta), addr(stats), addr(output), plane, channels, cpg, stream)
    })())
}

/// `partials` holds two f64 per (group, chunk) slot; the kernels keep a
/// double-single (sum, sum of squares) in those 16 bytes.
pub unsafe fn group_norm_planar_multi_f32(
    input: *const f32, gamma: *const f32, beta: *const f32, partials: *mut f64, stats: *mut f32,
    output: *mut f32, width: u32, height: u32, channels: u32, groups_: u32, chunk_count: u32, eps: f32,
    stream: cudaStream_t,
) -> cudaError_t {
    if width == 0 || height == 0 || channels == 0 || groups_ == 0 || chunk_count == 0 {
        return 0;
    }
    if channels % groups_ != 0 {
        return INVALID;
    }
    // The partial and combine kernels read and write each slot as one 16-byte vector.
    if !aligned(16, &[addr(partials)]) {
        return INVALID;
    }
    let plane = width.wrapping_mul(height);
    let cpg = channels / groups_;
    let elems = plane as u64 * cpg as u64;
    let (hi, lo) = count_parts(elems);
    let vec4 = elems % 4 == 0 && aligned(16, &[addr(input)]);
    let chunk_len = elems.div_ceil(chunk_count as u64);
    let chunk_len = if vec4 { chunk_len.next_multiple_of(4) } else { chunk_len };
    status((|| {
        launch("diff_gn_partials", VEC4[vec4 as usize], [groups_, chunk_count, 1], stream, |a| {
            a.buffer("input", addr(input)).buffer("input4", addr(input)).buffer("partials", addr(partials))
                .u64("group_elems", elems).u64("chunk_len", chunk_len).u32("chunk_count", chunk_count)
        })?;
        launch("diff_gn_combine", OFF, [groups_, 1, 1], stream, |a| {
            a.buffer("partials", addr(partials)).buffer("stats", addr(stats)).u32("chunk_count", chunk_count)
                .u32("count_hi", hi).u32("count_lo", lo).f32("eps", eps)
        })?;
        gn_apply(addr(input), addr(gamma), addr(beta), addr(stats), addr(output), plane, channels, cpg, stream)
    })())
}

pub unsafe fn upsample2x_planar_f32(
    src: *const f32, dst: *mut f32, width: u32, height: u32, channels: u32, stream: cudaStream_t,
) -> cudaError_t {
    if width == 0 || height == 0 || channels == 0 {
        return 0;
    }
    let (variant, rows, y) = if width % 2 == 0 && aligned(8, &[addr(src)]) && aligned(16, &[addr(dst)]) {
        let half_w = width / 2;
        let wg = half_w.next_power_of_two().clamp(32, 256);
        (UPSAMPLE[1 + wg.trailing_zeros() as usize - 5], channels * height, half_w.div_ceil(wg))
    } else {
        (UPSAMPLE[0], channels * height * 2, groups(width as u64 * 2, 256))
    };
    status(launch("diff_upsample2x", variant, [rows, y, 1], stream, |a| {
        a.buffer("src", addr(src)).buffer("src2", addr(src)).buffer("dst", addr(dst)).buffer("dst4", addr(dst))
            .u32("width", width)
    }))
}

pub unsafe fn pixel_shuffle_planar_f32(
    input: *const f32, bias: *const f32, output: *mut f32, in_width: u32, in_height: u32, out_channels: u32,
    scale: u32, stream: cudaStream_t,
) -> cudaError_t {
    if in_width == 0 || in_height == 0 || out_channels == 0 || scale == 0 {
        return INVALID;
    }
    let rows = out_channels * in_height * scale;
    status(launch("diff_pixel_shuffle", OFF, rows_grid(groups(in_width as u64 * scale as u64, 256), rows), stream, |a| {
        a.buffer("input", addr(input)).buffer("bias", addr(bias)).buffer("output", addr(output))
            .u32("in_width", in_width).u32("in_height", in_height).u32("scale", scale).u32("rows", rows)
    }))
}

pub unsafe fn gather_rows_colblock_f32(
    src: *const f32, row_idx: *const u32, colblock_idx: *const u32, output: *mut f32, out_rows: u32,
    src_row_stride: u32, block_cols: u32, stream: cudaStream_t,
) -> cudaError_t {
    if out_rows == 0 || block_cols == 0 {
        return 0;
    }
    let vec4 = block_cols % 4 == 0 && src_row_stride % 4 == 0 && aligned(16, &[addr(src), addr(output)]);
    let variant = ROWS_GATHER[2 * usize::from(!colblock_idx.is_null()) + vec4 as usize];
    status(launch("diff_gather_rows_colblock", variant, [out_rows.div_ceil(4), 1, 1], stream, |a| {
        a.buffer("src", addr(src)).buffer("src4", addr(src)).buffer("row_idx", addr(row_idx))
            .buffer("colblock_idx", or_dummy(addr(colblock_idx), addr(row_idx))).buffer("output", addr(output))
            .buffer("output4", addr(output)).u32("out_rows", out_rows).u32("src_row_stride", src_row_stride)
            .u32("block_cols", block_cols)
    }))
}

pub unsafe fn gather_cols_f32(
    src: *const f32, col_idx: *const u32, output: *mut f32, rows: u32, src_cols: u32, out_cols: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if rows == 0 || out_cols == 0 {
        return 0;
    }
    let vec4 = out_cols % 4 == 0 && aligned(16, &[addr(col_idx), addr(output)]);
    let x = groups(if vec4 { out_cols / 4 } else { out_cols } as u64, 256);
    status(launch("diff_gather_cols", VEC4[vec4 as usize], rows_grid(x, rows), stream, |a| {
        a.buffer("src", addr(src)).buffer("col_idx", addr(col_idx)).buffer("col_idx4", addr(col_idx))
            .buffer("output", addr(output)).buffer("output4", addr(output)).u32("src_cols", src_cols)
            .u32("out_cols", out_cols).u32("rows", rows)
    }))
}

pub unsafe fn gather27_f16(
    src: *const f32, neighbors: *const u32, out: *mut u16, row0: u32, rows: u32, n_total: u32, ci: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if rows == 0 || ci == 0 {
        return 0;
    }
    let width = if ci % 4 == 0 && aligned(16, &[addr(src)]) && aligned(8, &[addr(out)]) {
        2
    } else if ci % 2 == 0 && aligned(8, &[addr(src)]) && aligned(4, &[addr(out)]) {
        1
    } else {
        0
    };
    status(launch("diff_gather27_f16", GATHER27[width], [rows, 1, 1], stream, |a| {
        a.buffer("src", addr(src)).buffer("src2", addr(src)).buffer("src4", addr(src))
            .buffer("neighbors", addr(neighbors)).buffer("out16", addr(out)).buffer("out32", addr(out))
            .buffer("out64", addr(out)).u32("row0", row0).u32("n_total", n_total).u32("ci", ci)
    }))
}

pub unsafe fn beam_cache_reorder_append_f32(
    prior: *const f32, step: *const f32, parents: *const u32, output: *mut f32, prior_sequence: u32,
    output_beams: u32, cols: u32, stream: cudaStream_t,
) -> cudaError_t {
    let rows = output_beams * (prior_sequence + 1);
    if rows == 0 || cols == 0 {
        return 0;
    }
    let vec4 = cols % 4 == 0 && aligned(16, &[addr(prior), addr(step), addr(output)]);
    let x = groups(if vec4 { cols / 4 } else { cols } as u64, 256);
    status(launch("diff_beam_reorder_append", VEC4[vec4 as usize], rows_grid(x, rows), stream, |a| {
        a.buffer("prior", addr(prior)).buffer("prior4", addr(prior)).buffer("step", addr(step))
            .buffer("step4", addr(step)).buffer("parents", addr(parents)).buffer("output", addr(output))
            .buffer("output4", addr(output)).u32("prior_sequence", prior_sequence).u32("cols", cols)
            .u32("rows", rows)
    }))
}

fn elem(op: usize, a: u64, b: u64, output: u64, n: usize, k: f32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return 0;
    }
    let vec4 = n % 4 == 0 && aligned(16, &[a, b, output]);
    let x = groups(if vec4 { n / 4 } else { n } as u64, 256);
    status(launch("diff_esrgan_elem", ELEM[2 * op + vec4 as usize], [x, 1, 1], stream, |args| {
        args.buffer("a", a).buffer("a4", a).buffer("b", b).buffer("b4", b).buffer("output", output)
            .buffer("output4", output).u64("n", n as u64).f32("k", k)
    }))
}

pub unsafe fn realesrgan_lrelu_f32(
    input: *const f32, output: *mut f32, n: usize, slope: f32, stream: cudaStream_t,
) -> cudaError_t {
    elem(0, addr(input), addr(input), addr(output), n, slope, stream)
}

pub unsafe fn realesrgan_scale_add_f32(
    base: *const f32, delta: *const f32, output: *mut f32, n: usize, scale: f32, stream: cudaStream_t,
) -> cudaError_t {
    elem(1, addr(base), addr(delta), addr(output), n, scale, stream)
}

fn bias_lrelu(f16: bool, data: u64, bias: u64, plane: usize, n: usize, slope: f32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return 0;
    }
    if plane == 0 {
        return INVALID;
    }
    let vec4 = n % 4 == 0 && plane % 4 == 0 && aligned(if f16 { 8 } else { 16 }, &[data]);
    let x = groups(if vec4 { plane / 4 } else { plane } as u64, 256);
    let rows = n.div_ceil(plane) as u32;
    status(launch("diff_esrgan_bias_lrelu", BIAS_LRELU[2 * f16 as usize + vec4 as usize], rows_grid(x, rows), stream, |a| {
        a.buffer("data", data).buffer("data4", data).buffer("data16", data).buffer("data64", data)
            .buffer("bias", bias).u64("plane", plane as u64).u64("n", n as u64).f32("slope", slope).u32("rows", rows)
    }))
}

pub unsafe fn realesrgan_bias_lrelu_f16(
    data: *mut u16, bias: *const f32, plane: usize, n: usize, slope: f32, stream: cudaStream_t,
) -> cudaError_t {
    bias_lrelu(true, addr(data), addr(bias), plane, n, slope, stream)
}

pub unsafe fn realesrgan_bias_lrelu_f32(
    data: *mut f32, bias: *const f32, plane: usize, n: usize, slope: f32, stream: cudaStream_t,
) -> cudaError_t {
    bias_lrelu(false, addr(data), addr(bias), plane, n, slope, stream)
}

/// dst32 = base + scale * (delta + bias[c]); `delta32` null takes `delta16`,
/// `bias` and `dst16` are optional.
pub unsafe fn realesrgan_spine_axpb(
    base: *const f32, delta32: *const f32, delta16: *const u16, bias: *const f32, dst32: *mut f32,
    dst16: *mut u16, plane: usize, n: usize, scale: f32, stream: cudaStream_t,
) -> cudaError_t {
    if n == 0 {
        return 0;
    }
    if plane == 0 {
        return INVALID;
    }
    let (b, d32, d16, bias, o32, o16) = (addr(base), addr(delta32), addr(delta16), addr(bias), addr(dst32), addr(dst16));
    let half = delta32.is_null();
    let vec4 = n % 4 == 0 && plane % 4 == 0 && aligned(16, &[b, d32, o32]) && aligned(8, &[d16, o16]);
    let variant = 8 * half as usize + 4 * usize::from(bias != 0) + 2 * usize::from(o16 != 0) + vec4 as usize;
    let x = groups(if vec4 { plane / 4 } else { plane } as u64, 256);
    let rows = n.div_ceil(plane) as u32;
    let (d32, d16, bias, o16) = (or_dummy(d32, b), or_dummy(d16, b), or_dummy(bias, b), or_dummy(o16, o32));
    status(launch("diff_esrgan_spine_axpb", SPINE[variant], rows_grid(x, rows), stream, |a| {
        a.buffer("base", b).buffer("base4", b).buffer("d32", d32).buffer("d32x4", d32).buffer("d16", d16)
            .buffer("d16x4", d16).buffer("bias", bias).buffer("dst32", o32).buffer("dst32x4", o32)
            .buffer("dst16", o16).buffer("dst16x4", o16).u64("plane", plane as u64).u64("n", n as u64)
            .f32("scale", scale).u32("rows", rows)
    }))
}

pub unsafe fn realesrgan_quantize_rgb8_f32(
    input: *const f32, output: *mut u8, plane: usize, stream: cudaStream_t,
) -> cudaError_t {
    if plane == 0 {
        return 0;
    }
    let vec4 = plane % 4 == 0 && aligned(16, &[addr(input)]) && aligned(4, &[addr(output)]);
    let x = groups(if vec4 { plane / 4 } else { plane } as u64, 256);
    status(launch("diff_esrgan_quantize_rgb8", VEC4[vec4 as usize], [x, 1, 1], stream, |a| {
        a.buffer("input", addr(input)).buffer("input4", addr(input)).buffer("output", addr(output))
            .buffer("output32", addr(output)).u64("plane", plane as u64)
    }))
}

pub unsafe fn birefnet_relu_f32(input: *const f32, output: *mut f32, n: usize, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return 0;
    }
    let vec4 = n % 4 == 0 && aligned(16, &[addr(input), addr(output)]);
    let x = groups(if vec4 { n / 4 } else { n } as u64, 256);
    status(launch("diff_birefnet_relu", VEC4[vec4 as usize], [x, 1, 1], stream, |a| {
        a.buffer("input", addr(input)).buffer("input4", addr(input)).buffer("output", addr(output))
            .buffer("output4", addr(output)).u64("n", n as u64)
    }))
}

pub unsafe fn birefnet_resize_bilinear_f32(
    input: *const f32, output: *mut f32, in_width: u32, in_height: u32, out_width: u32, out_height: u32,
    channels: u32, align_corners: u32, stream: cudaStream_t,
) -> cudaError_t {
    if in_width == 0 || in_height == 0 || out_width == 0 || out_height == 0 || channels == 0 {
        return INVALID;
    }
    let rows = channels * out_height;
    let vec4 = out_width % 4 == 0 && aligned(16, &[addr(output)]);
    let variant = RESIZE[2 * usize::from(align_corners != 0) + vec4 as usize];
    let x = groups(if vec4 { out_width / 4 } else { out_width } as u64, 256);
    status(launch("diff_birefnet_resize", variant, rows_grid(x, rows), stream, |a| {
        a.buffer("input", addr(input)).buffer("output", addr(output)).buffer("output4", addr(output))
            .u32("in_width", in_width)
            .u32("in_height", in_height).u32("out_width", out_width).u32("out_height", out_height).u32("rows", rows)
    }))
}

pub unsafe fn birefnet_tokens_to_planar_f32(
    input: *const f32, output: *mut f32, tokens: u32, channels: u32, stream: cudaStream_t,
) -> cudaError_t {
    if tokens == 0 || channels == 0 {
        return 0;
    }
    status(launch("diff_birefnet_tokens_to_planar", OFF, rows_grid(channels.div_ceil(32), tokens.div_ceil(32)), stream, |a| {
        a.buffer("input", addr(input)).buffer("output", addr(output)).u32("tokens", tokens).u32("channels", channels)
    }))
}

pub unsafe fn birefnet_image_to_patches_f32(
    input: *const f32, output: *mut f32, image_width: u32, image_height: u32, out_width: u32, out_height: u32,
    channels: u32, stream: cudaStream_t,
) -> cudaError_t {
    if image_width == 0 || image_height == 0 || out_width == 0 || out_height == 0 || channels == 0
        || image_width % out_width != 0 || image_height % out_height != 0
    {
        return INVALID;
    }
    let out_channels = channels * (image_width / out_width) * (image_height / out_height);
    let rows = out_channels * out_height;
    status(launch("diff_birefnet_image_to_patches", OFF, rows_grid(groups(out_width as u64, 256), rows), stream, |a| {
        a.buffer("input", addr(input)).buffer("output", addr(output)).u32("image_width", image_width)
            .u32("image_height", image_height).u32("out_width", out_width).u32("out_height", out_height)
            .u32("rows", rows)
    }))
}

pub unsafe fn birefnet_global_avg_pool_f32(
    input: *const f32, output: *mut f32, plane: u32, channels: u32, stream: cudaStream_t,
) -> cudaError_t {
    if plane == 0 || channels == 0 {
        return INVALID;
    }
    let vec4 = plane % 4 == 0 && aligned(16, &[addr(input)]);
    status(launch("diff_birefnet_global_avg_pool", VEC4[vec4 as usize], [channels, 1, 1], stream, |a| {
        a.buffer("input", addr(input)).buffer("input4", addr(input)).buffer("output", addr(output))
            .u32("plane", plane)
    }))
}

fn plane_op(op: usize, input: u64, logits: u64, output: u64, plane: u32, channels: u32, stream: cudaStream_t) -> cudaError_t {
    if plane == 0 || channels == 0 {
        return 0;
    }
    let vec4 = plane % 4 == 0 && aligned(16, &[output]) && (op == 0 || aligned(16, &[input, logits]));
    let x = groups(if vec4 { plane / 4 } else { plane } as u64, 256);
    status(launch("diff_birefnet_plane_op", ELEM[2 * op + vec4 as usize], rows_grid(x, channels), stream, |a| {
        a.buffer("input", input).buffer("input4", input).buffer("logits", logits).buffer("logits4", logits)
            .buffer("output", output).buffer("output4", output).u32("plane", plane).u32("rows", channels)
    }))
}

pub unsafe fn birefnet_broadcast_f32(
    input: *const f32, output: *mut f32, plane: u32, channels: u32, stream: cudaStream_t,
) -> cudaError_t {
    plane_op(0, addr(input), addr(input), addr(output), plane, channels, stream)
}

pub unsafe fn birefnet_mul_sigmoid_mask_f32(
    input: *const f32, logits: *const f32, output: *mut f32, plane: u32, channels: u32, stream: cudaStream_t,
) -> cudaError_t {
    plane_op(1, addr(input), addr(logits), addr(output), plane, channels, stream)
}

pub unsafe fn birefnet_deform_im2col_f32_to_f16(
    input: *const f32, offset: *const f32, modulator: *const f32, output: *mut u16, width: u32, height: u32,
    channels: u32, kernel: u32, padding: u32, p0: u32, m_chunk: u32, stream: cudaStream_t,
) -> cudaError_t {
    if width == 0 || height == 0 || channels == 0 || kernel == 0 || m_chunk == 0 {
        return INVALID;
    }
    let rows = channels * kernel * kernel;
    let pair = m_chunk % 2 == 0 && aligned(4, &[addr(output)]);
    let x = groups(if pair { m_chunk / 2 } else { m_chunk } as u64, 256);
    status(launch("diff_birefnet_deform_im2col", PAIR[pair as usize], rows_grid(x, rows), stream, |a| {
        a.buffer("input", addr(input)).buffer("offset", addr(offset)).buffer("modulator", addr(modulator))
            .buffer("output", addr(output)).buffer("out32", addr(output)).u32("width", width).u32("height", height).u32("kernel", kernel)
            .u32("padding", padding).u32("p0", p0).u32("m_chunk", m_chunk).u32("rows", rows)
    }))
}

pub unsafe fn birefnet_swin_attention_f32(
    q: *const f32, k: *const f32, v: *const f32, relative_bias: *const f32, regions: *const u32,
    output: *mut f32, windows: u32, heads: u32, window_tokens: u32, head_dim: u32, scale: f32,
    stream: cudaStream_t,
) -> cudaError_t {
    if windows == 0 || heads == 0 || window_tokens == 0 || head_dim != 32 || window_tokens > 144 {
        return INVALID;
    }
    let work = windows * heads * window_tokens;
    let variant = SWIN[2 * usize::from(!regions.is_null()) + usize::from(aligned(16, &[addr(k)]))];
    status(launch("diff_birefnet_swin", variant, [work.div_ceil(4), 1, 1], stream, |a| {
        a.buffer("q", addr(q)).buffer("k", addr(k)).buffer("k4", addr(k)).buffer("v", addr(v))
            .buffer("relative_bias", addr(relative_bias)).buffer("regions", or_dummy(addr(regions), addr(q)))
            .buffer("output", addr(output)).u32("work_count", work).u32("heads", heads)
            .u32("window_tokens", window_tokens).f32("scale", scale)
    }))
}

pub unsafe fn sam3_sine_embed_f32(
    ref_points: *const f32, out: *mut f32, queries: u32, half: u32, stream: cudaStream_t,
) -> cudaError_t {
    if queries == 0 || half == 0 || half % 2 != 0 {
        return INVALID;
    }
    let total = queries * 2 * half;
    status(launch("diff_sam3_sine_embed", OFF, [total.div_ceil(256), 1, 1], stream, |a| {
        a.buffer("ref_box", addr(ref_points)).buffer("output", addr(out)).u32("half", half).u32("total", total)
    }))
}

pub unsafe fn sam3_rpb_axial_f32(
    ref_points: *const f32, dx: *mut f32, dy: *mut f32, queries: u32, width: u32, height: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if queries == 0 || width == 0 || height == 0 {
        return INVALID;
    }
    let x = groups(width as u64 + height as u64, 256);
    status(launch("diff_sam3_rpb_axial", OFF, rows_grid(x, queries), stream, |a| {
        a.buffer("ref_box", addr(ref_points)).buffer("dx", addr(dx)).buffer("dy", addr(dy)).u32("width", width)
            .u32("height", height).u32("rows", queries)
    }))
}

pub unsafe fn sam3_refine_boxes_f32(
    ref_points: *const f32, delta: *const f32, out: *mut f32, n: u32, stream: cudaStream_t,
) -> cudaError_t {
    if n == 0 {
        return INVALID;
    }
    status(launch("diff_sam3_refine_boxes", OFF, [n.div_ceil(256), 1, 1], stream, |a| {
        a.buffer("ref_box", addr(ref_points)).buffer("delta", addr(delta)).buffer("output", addr(out)).u32("n", n)
    }))
}

pub unsafe fn rpb_expand_f32(
    ry: *const f32, rx: *const f32, bias: *mut f32, queries: u32, height: u32, width: u32, heads: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if queries == 0 || height == 0 || width == 0 || heads == 0 {
        return 0;
    }
    let grid = [groups(height as u64 * width as u64, 256), queries + 1, heads];
    status(launch("diff_rpb_expand", OFF, grid, stream, |a| {
        a.buffer("ry", addr(ry)).buffer("rx", addr(rx)).buffer("bias", addr(bias)).u32("queries", queries)
            .u32("height", height).u32("width", width).u32("heads", heads)
    }))
}

pub unsafe fn softcap_addmask_f32(
    scores: *mut f32, key_mask: *const f32, rows: u32, cols: u32, softcap: f32, stream: cudaStream_t,
) -> cudaError_t {
    if rows == 0 || cols == 0 {
        return 0;
    }
    let mask = or_dummy(addr(key_mask), addr(scores));
    let vec4 = cols % 4 == 0 && aligned(16, &[addr(scores), mask]);
    let variant = SOFTCAP[2 * usize::from(!key_mask.is_null()) + vec4 as usize];
    status(launch("diff_softcap_addmask", variant, rows_grid(1, rows), stream, |a| {
        a.buffer("scores", addr(scores)).buffer("scores4", addr(scores)).buffer("key_mask", mask)
            .buffer("key_mask4", mask).u32("cols", cols).f32("softcap", softcap).u32("rows", rows)
    }))
}

/// CUDA's workgroup width (256 below 1024 keys, else 1024); a row of at most
/// four keys per thread stays in registers, only as many slots as it needs.
#[allow(clippy::too_many_arguments)]
fn softmax(
    mode: usize, logits: u64, probs: u64, row_count: u32, row_stride: u32, seq_len: u32, motion_tokens: u32,
    band: u32, stream: cudaStream_t,
) -> cudaError_t {
    let wide = seq_len >= 1024;
    let per = seq_len.div_ceil(if wide { 1024 } else { 256 });
    let cached = if per <= 4 { per as usize } else { 0 };
    status(launch("diff_softmax_rows", SOFTMAX[mode][wide as usize][cached], [row_count, 1, 1], stream, |a| {
        a.buffer("logits", logits).buffer("probs", probs).u32("row_stride", row_stride).u32("seq_len", seq_len)
            .u32("motion_tokens", motion_tokens).u32("band", band)
    }))
}

pub unsafe fn softmax_rows_precise_f32(
    logits: *const f32, probs: *mut f32, row_count: u32, row_stride: u32, seq_len: u32, stream: cudaStream_t,
) -> cudaError_t {
    if row_count == 0 || seq_len == 0 {
        return 0;
    }
    softmax(0, addr(logits), addr(probs), row_count, row_stride, seq_len, 0, 0, stream)
}

pub unsafe fn softmax_rows_motion_text_f32(
    logits: *const f32, probs: *mut f32, row_count: u32, row_stride: u32, seq_len: u32, motion_tokens: u32,
    band_radius: u32, stream: cudaStream_t,
) -> cudaError_t {
    if row_count == 0 || seq_len == 0 {
        return 0;
    }
    if motion_tokens == 0 || motion_tokens >= seq_len {
        return INVALID;
    }
    softmax(1, addr(logits), addr(probs), row_count, row_stride, seq_len, motion_tokens, band_radius, stream)
}

pub unsafe fn softmax_rows_sliding_f32(
    logits: *const f32, probs: *mut f32, row_count: u32, row_stride: u32, seq_len: u32, window: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if row_count == 0 || seq_len == 0 {
        return 0;
    }
    softmax(2, addr(logits), addr(probs), row_count, row_stride, seq_len, 0, window, stream)
}
