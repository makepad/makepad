// Qwen3-VL family vision tower (clip arch, projector "qwen3vl_merger"), on
// Metal, CUDA or Vulkan. Configuration comes from the mmproj GGUF.
//
// Loads the separate mmproj GGUF, preprocesses an RGB image (smart-resize +
// normalize + block-major patch unfold), runs the configured vision transformer
// with 2D vision rope and full bidirectional flash attention, and returns the
// projected [n_tokens x proj_dim] embeddings ready for LLM prefill injection.
//
// Reference implementation: llama.cpp tools/mtmd (clip.cpp models/qwen3vl.cpp,
// mtmd-image.cpp mtmd_image_preprocessor_dyn_size). Preprocessing here is an
// exact port; the graph mirrors the reference node-for-node. Parity is
// validated by the vlm-vision-probe bin against dumps from
// tools/vlm_oracle/clip_dump.
//
// The tower runs on Metal, CUDA or Vulkan from one graph builder. The only
// backend-conditional detail is the K/V dtype fed to the one `flash_attn_ext`
// node: Metal casts K/V to f16; CUDA and Vulkan keep them f32. CUDA's maskless
// (non-causal) kernel is the f32 roformer path. All are gated against the
// same CPU oracle; f32 K/V scores marginally closer to it.
//
// Config, not fork: Qwen3.5-9B and Qwen3.8-27B share this tower exactly (27
// blocks, n_embd 1152, ffn 4304, 16 heads, patch 16, merge 2, no deepstack);
// they differ only in `clip.vision.projection_dim` (4096 vs 5120), which is
// read from the GGUF. Qwen3.5-4B uses 24 blocks, n_embd 1024 and proj_dim 2560.

use std::collections::{BTreeMap, VecDeque};

use crate::metal_compiled::{prepare_graph, MetalGraphSession, MetalGraphTensorWrite};
use crate::{
    BufferUsage, Context, CudaExecRuntime, CudaRawGraphSession, Graph, Op, Prec, ScaleMode,
    TensorId, TensorType, UnaryOp, GGML_ROPE_TYPE_NEOX, GGML_ROPE_TYPE_VISION,
};
use crate::cuda_exec::CudaGraphOptions;
use makepad_ai_metal::{BufferStorageMode, MetalRuntime};
#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::vulkan_exec::{VulkanExecRuntime, VulkanRawGraphSession};

/// Which device the tower runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisionBackend {
    Metal,
    Cuda,
    Vulkan,
}

/// Arithmetic choices for one vision tower. Defaults are the production
/// winners; parity tools can construct the reference paths explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisionExecutionConfig {
    /// CUDA's optional f16 activation cast for GEMM. Vulkan accumulates
    /// f16/f32 weights against f32 activations in f32.
    pub use_f16_gemm: bool,
    pub tiled_roformer: bool,
}

impl Default for VisionExecutionConfig {
    fn default() -> Self {
        Self {
            use_f16_gemm: true,
            tiled_roformer: true,
        }
    }
}

enum VisionRuntime {
    Metal(MetalRuntime),
    Cuda(Box<CudaExecRuntime>),
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Vulkan(Box<VulkanExecRuntime>),
}

enum VisionSession {
    Metal(MetalGraphSession),
    Cuda(Box<CudaRawGraphSession>),
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Vulkan(Box<VulkanRawGraphSession>),
}

impl VisionSession {
    fn new(
        runtime: &VisionRuntime,
        ctx: &Context,
        graph: &Graph,
        output: TensorId,
        execution: VisionExecutionConfig,
    ) -> Result<Self> {
        Ok(match runtime {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            VisionRuntime::Vulkan(runtime) => {
                Self::Vulkan(Box::new(runtime.create_vision_graph_session(ctx, graph, &[output])?))
            }
            VisionRuntime::Metal(runtime) => {
                let prepared = prepare_graph(ctx, graph, runtime.features()).map_err(LlamaError::format)?;
                Self::Metal(
                    MetalGraphSession::from_runtime(
                        runtime.clone(),
                        ctx,
                        &prepared,
                        BufferStorageMode::Shared,
                        BufferStorageMode::Shared,
                    )
                    .map_err(LlamaError::format)?,
                )
            }
            VisionRuntime::Cuda(runtime) => Self::Cuda(Box::new(runtime.create_raw_graph_session_with_options(
                ctx,
                graph,
                &[output],
                CudaGraphOptions {
                    use_f16_gemm: execution.use_f16_gemm,
                    tiled_roformer: execution.tiled_roformer,
                },
            )?)),
        })
    }

    fn execute(&self, ctx: &Context, writes: &[(TensorId, &[u8])], output: TensorId) -> Result<Vec<f32>> {
        let outputs = match self {
            Self::Metal(session) => {
                let writes: Vec<_> =
                    writes.iter().map(|&(tensor_id, bytes)| MetalGraphTensorWrite { tensor_id, bytes }).collect();
                session.execute(ctx, &writes, &[output]).map_err(LlamaError::format)?.outputs
            }
            Self::Cuda(session) => session.execute(ctx, writes, &[output])?,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Self::Vulkan(session) => session.execute(ctx, writes, &[output])?,
        };
        let bytes = outputs.get(&output).ok_or_else(|| LlamaError::format("vision graph returned no output"))?;
        Ok(bytes_to_f32s(bytes))
    }
}

use crate::error::{LlamaError, Result};
use crate::gemma4::Gemma4Image;
use crate::gguf::{GgufArray, GgufFile, GgufValue};
use crate::model::{check_ranges, MAX_LAYERS, MAX_WIDTH};
use crate::weights::{GgufWeightLayout, LoadedGgufWeights};

#[derive(Clone, Debug)]
pub struct VisionConfig {
    pub image_size: usize,
    pub patch_size: usize,
    pub n_embd: usize,
    pub n_ffn: usize,
    pub n_layers: usize,
    pub n_heads: usize,
    pub proj_dim: usize,
    pub n_merge: usize,
    pub eps: f32,
    pub image_mean: [f32; 3],
    pub image_std: [f32; 3],
    pub min_pixels: usize,
    pub max_pixels: usize,
}

impl VisionConfig {
    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let arch = required_string(gguf, "general.architecture")?;
        if arch != "clip" {
            return Err(LlamaError::unsupported(format!(
                "mmproj general.architecture must be 'clip', got '{arch}'"
            )));
        }
        let projector = required_string(gguf, "clip.projector_type")?;
        if !matches!(
            projector.as_str(),
            "qwen3vl_merger" | "qwen4vl_merger" | "qwen4_merger"
        ) {
            return Err(LlamaError::unsupported(format!(
                "unsupported clip.projector_type '{projector}' (expected qwen3vl_merger or qwen4vl_merger)"
            )));
        }
        let patch_size = required_usize(gguf, "clip.vision.patch_size")?;
        let n_merge = optional_usize(gguf, "clip.vision.spatial_merge_size")?.unwrap_or(2);
        // reference defaults: set_limit_image_tokens(8, 4096) — one output token
        // covers (patch_size * n_merge)^2 pixels
        let token_pixels = (patch_size * n_merge) * (patch_size * n_merge);
        let min_pixels =
            optional_usize(gguf, "clip.vision.image_min_pixels")?.unwrap_or(8 * token_pixels);
        let max_pixels =
            optional_usize(gguf, "clip.vision.image_max_pixels")?.unwrap_or(4096 * token_pixels);
        Ok(Self {
            image_size: required_usize(gguf, "clip.vision.image_size")?,
            patch_size,
            n_embd: required_usize(gguf, "clip.vision.embedding_length")?,
            n_ffn: required_usize(gguf, "clip.vision.feed_forward_length")?,
            n_layers: required_usize(gguf, "clip.vision.block_count")?,
            n_heads: required_usize(gguf, "clip.vision.attention.head_count")?,
            proj_dim: required_usize(gguf, "clip.vision.projection_dim")?,
            n_merge,
            eps: optional_f32(gguf, "clip.vision.attention.layer_norm_epsilon")?.unwrap_or(1e-6),
            image_mean: required_f32_3(gguf, "clip.vision.image_mean")?,
            image_std: required_f32_3(gguf, "clip.vision.image_std")?,
            min_pixels,
            max_pixels,
        })
    }

    pub fn head_dim(&self) -> usize {
        self.n_embd / self.n_heads
    }

    /// Pixels per merged output token edge (32 for qwen3.5).
    pub fn align_size(&self) -> usize {
        self.patch_size * self.n_merge
    }

    fn patch_grid(&self, width: usize, height: usize) -> (usize, usize) {
        let (w, h) = calc_size_preserved_ratio(
            width, height, self.align_size(), self.min_pixels, self.max_pixels,
        );
        (w / self.patch_size, h / self.patch_size)
    }

    /// The grid the tower will append for an RGB image of this size, without its pixels.
    pub fn token_grid(&self, width: usize, height: usize) -> (usize, usize) {
        let (w, h) = self.patch_grid(width, height);
        (merged_edge(w), merged_edge(h))
    }

    /// Temporal patch stride for native video encoding (2 frames per temporal token).
    pub fn temporal_patch_size(&self) -> usize {
        2
    }

    /// The 3D `(tokens_t, tokens_h, tokens_w)` grid for a video of `n_frames` RGB frames.
    pub fn video_token_grid(&self, n_frames: usize, width: usize, height: usize) -> (usize, usize, usize) {
        let (tokens_w, tokens_h) = self.token_grid(width, height);
        let tokens_t = n_frames.div_ceil(self.temporal_patch_size());
        (tokens_t, tokens_h, tokens_w)
    }
}

// The qwen3vl tower groups patches in 2x2 blocks.
fn merged_edge(patches: usize) -> usize {
    patches / 2
}

/// A preprocessed image ready for the vision tower.
pub struct PreparedImage {
    /// Resized width/height in pixels (multiples of align_size).
    pub width: usize,
    pub height: usize,
    /// Normalized resized image, interleaved RGB f32 — layout identical to the
    /// reference clip_image_f32 buffer, kept for parity testing.
    pub pixels: Vec<f32>,
    /// Patch matrix [n_patches rows x (3*patch*patch) cols] in block-major
    /// token order; each row is (channel, ky, kx) with kx fastest, matching
    /// the conv weight layout.
    pub patches: Vec<f32>,
    /// Grid size in patches.
    pub grid_w: usize,
    pub grid_h: usize,
}

impl PreparedImage {
    pub fn n_patches(&self) -> usize {
        self.grid_w * self.grid_h
    }

    /// Output tokens after 2x2 spatial merge.
    pub fn n_tokens(&self) -> usize {
        self.n_patches() / 4
    }

    pub fn tokens_w(&self) -> usize {
        merged_edge(self.grid_w)
    }

    pub fn tokens_h(&self) -> usize {
        merged_edge(self.grid_h)
    }
}

/// A preprocessed multi-frame video ready for the Qwen-VL / Qwen4 vision tower.
///
/// Consecutive frame pairs `(2*t, min(2*t + 1, n_frames - 1))` fold into one
/// temporal slice (`grid_t = ceil(n_frames / 2)`), feeding the tower's two
/// temporal conv kernels `v.patch_embd.weight` (`patches_t0`) and
/// `v.patch_embd.weight.1` (`patches_t1`). When `n_frames == 1`, `patches_t0`
/// and `patches_t1` are identical and `grid_t == 1`, matching `PreparedImage`.
pub struct PreparedVideo {
    pub width: usize,
    pub height: usize,
    pub grid_t: usize,
    pub grid_h: usize,
    pub grid_w: usize,
    /// First-frame temporal patches `[grid_t * grid_h * grid_w, 3 * patch * patch]`.
    pub patches_t0: Vec<f32>,
    /// Second-frame temporal patches `[grid_t * grid_h * grid_w, 3 * patch * patch]`.
    pub patches_t1: Vec<f32>,
}

impl PreparedVideo {
    pub fn n_patches_per_frame(&self) -> usize {
        self.grid_w * self.grid_h
    }

    pub fn n_patches(&self) -> usize {
        self.grid_t * self.grid_w * self.grid_h
    }

    pub fn tokens_t(&self) -> usize {
        self.grid_t
    }

    pub fn tokens_h(&self) -> usize {
        merged_edge(self.grid_h)
    }

    pub fn tokens_w(&self) -> usize {
        merged_edge(self.grid_w)
    }

    pub fn n_tokens(&self) -> usize {
        self.grid_t * self.tokens_h() * self.tokens_w()
    }
}

/// Port of mtmd-image.cpp img_tool::calc_size_preserved_ratio.
pub fn calc_size_preserved_ratio(
    width: usize,
    height: usize,
    align_size: usize,
    min_pixels: usize,
    max_pixels: usize,
) -> (usize, usize) {
    let f = align_size as f32;
    let round_by = |x: f32| ((x / f).round() as usize) * align_size;
    let ceil_by = |x: f32| ((x / f).ceil() as usize) * align_size;
    let floor_by = |x: f32| ((x / f).floor() as usize) * align_size;

    let mut w_bar = round_by(width as f32).max(align_size);
    let mut h_bar = round_by(height as f32).max(align_size);

    if h_bar * w_bar > max_pixels {
        let beta = ((height * width) as f32 / max_pixels as f32).sqrt();
        h_bar = floor_by(height as f32 / beta).max(align_size);
        w_bar = floor_by(width as f32 / beta).max(align_size);
    } else if h_bar * w_bar < min_pixels {
        let beta = (min_pixels as f32 / (height * width) as f32).sqrt();
        h_bar = ceil_by(height as f32 * beta);
        w_bar = ceil_by(width as f32 * beta);
    }
    (w_bar, h_bar)
}

/// Port of mtmd-image.cpp img_tool::resize_bilinear with the (src-1)/target
/// ratio convention. Interior arithmetic is f64: the reference binary promotes
/// to double, and matching it keeps u8 truncation boundaries identical
/// (validated: 7 of 589824 values off by one step on the resize test image,
/// vs 1131 with f32).
fn resize_bilinear_u8(src: &[u8], sw: usize, sh: usize, tw: usize, th: usize) -> Vec<u8> {
    assert!(sw >= 2 && sh >= 2);
    let mut dst = vec![0u8; tw * th * 3];
    let x_ratio = (sw - 1) as f64 / tw as f64;
    let y_ratio = (sh - 1) as f64 / th as f64;
    for y in 0..th {
        for x in 0..tw {
            let px = x_ratio * x as f64;
            let py = y_ratio * y as f64;
            let x0 = (px as usize).min(sw - 2);
            let y0 = (py as usize).min(sh - 2);
            let xl = px - x0 as f64;
            let yl = py - y0 as f64;
            for c in 0..3 {
                let s00 = src[3 * (y0 * sw + x0) + c] as f64;
                let s01 = src[3 * (y0 * sw + x0 + 1) + c] as f64;
                let s10 = src[3 * ((y0 + 1) * sw + x0) + c] as f64;
                let s11 = src[3 * ((y0 + 1) * sw + x0 + 1) + c] as f64;
                let top = s00 + (s01 - s00) * xl;
                let bottom = s10 + (s11 - s10) * xl;
                dst[3 * (y * tw + x) + c] = (top + (bottom - top) * yl) as u8;
            }
        }
    }
    dst
}

/// Port of img_tool::resize with add_padding=true (the qwen path): scale to
/// fit, center, pad with black. For aspect-matching targets this reduces to a
/// plain resize.
fn resize_pad_u8(src: &[u8], sw: usize, sh: usize, tw: usize, th: usize) -> Vec<u8> {
    if sw == tw && sh == th {
        return src.to_vec();
    }
    let scale_w = tw as f32 / sw as f32;
    let scale_h = th as f32 / sh as f32;
    let scale = scale_w.min(scale_h);
    let new_w = ((sw as f32 * scale).ceil() as usize).min(tw);
    let new_h = ((sh as f32 * scale).ceil() as usize).min(th);
    let resized = resize_bilinear_u8(src, sw, sh, new_w, new_h);
    if new_w == tw && new_h == th {
        return resized;
    }
    let mut dst = vec![0u8; tw * th * 3];
    let off_x = (tw - new_w) / 2;
    let off_y = (th - new_h) / 2;
    for y in 0..new_h {
        let src_row = &resized[3 * y * new_w..3 * (y + 1) * new_w];
        let dst_start = 3 * ((y + off_y) * tw + off_x);
        dst[dst_start..dst_start + 3 * new_w].copy_from_slice(src_row);
    }
    dst
}

/// Reads a binary P6 (maxval 255) PPM: interleaved RGB8, width, height
/// (the test pictures of the vision tools).
pub fn read_ppm(path: &str) -> std::result::Result<(Vec<u8>, usize, usize), String> {
    let data = std::fs::read(path).map_err(|e| format!("read {path}: {e}"))?;
    let mut fields = Vec::new();
    let mut pos = 0usize;
    while fields.len() < 4 {
        while pos < data.len() && (data[pos] as char).is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= data.len() {
            return Err(format!("{path}: truncated ppm header"));
        }
        if data[pos] == b'#' {
            while pos < data.len() && data[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let start = pos;
        while pos < data.len() && !(data[pos] as char).is_ascii_whitespace() {
            pos += 1;
        }
        fields.push(String::from_utf8_lossy(&data[start..pos]).into_owned());
    }
    pos += 1;
    if fields[0] != "P6" || fields[3] != "255" {
        return Err(format!("{path}: not binary P6/255 ppm"));
    }
    let w: usize = fields[1].parse().map_err(|_| format!("{path}: bad width"))?;
    let h: usize = fields[2].parse().map_err(|_| format!("{path}: bad height"))?;
    let need = w * h * 3;
    if data.len() < pos + need {
        return Err(format!("{path}: short pixel payload"));
    }
    Ok((data[pos..pos + need].to_vec(), w, h))
}

/// Preprocess an interleaved RGB8 image for the vision tower.
pub fn preprocess_rgb8(
    rgb: &[u8],
    width: usize,
    height: usize,
    config: &VisionConfig,
) -> Result<PreparedImage> {
    if rgb.len() != width * height * 3 {
        return Err(LlamaError::format(format!(
            "rgb buffer size {} does not match {}x{}x3",
            rgb.len(),
            width,
            height
        )));
    }
    let patch = config.patch_size;
    let (grid_w, grid_h) = config.patch_grid(width, height);
    let (tw, th) = (grid_w * patch, grid_h * patch);
    let resized = resize_pad_u8(rgb, width, height, tw, th);

    // normalize: (v/255 - mean) / std, interleaved layout kept for parity checks
    let mut pixels = vec![0f32; tw * th * 3];
    for i in 0..tw * th {
        for c in 0..3 {
            let v = resized[3 * i + c] as f32 / 255.0;
            pixels[3 * i + c] = (v - config.image_mean[c]) / config.image_std[c];
        }
    }

    let patch_len = 3 * patch * patch;
    let n_patches = grid_w * grid_h;
    let mut patches = vec![0f32; n_patches * patch_len];

    // block-major token order: iterate 2x2 blocks row-major, then the 4
    // patches within each block row-major — matches the qwen3vl conv output
    // rearrangement, so 4 consecutive rows here form one merged output token.
    // Row layout is (c, ky, kx) with kx fastest, matching the flattened
    // [16,16,3,out] conv weight.
    let mut row = 0usize;
    for by in (0..grid_h).step_by(2) {
        for bx in (0..grid_w).step_by(2) {
            for dy in 0..2 {
                for dx in 0..2 {
                    let px0 = (bx + dx) * patch;
                    let py0 = (by + dy) * patch;
                    let out = &mut patches[row * patch_len..(row + 1) * patch_len];
                    let mut k = 0usize;
                    for c in 0..3 {
                        for ky in 0..patch {
                            let src_row = 3 * ((py0 + ky) * tw + px0);
                            for kx in 0..patch {
                                out[k] = pixels[src_row + 3 * kx + c];
                                k += 1;
                            }
                        }
                    }
                    row += 1;
                }
            }
        }
    }

    Ok(PreparedImage {
        width: tw,
        height: th,
        pixels,
        patches,
        grid_w,
        grid_h,
    })
}

/// Preprocess a sequence of interleaved RGB8 video frames (`frames.len() >= 1`)
/// using 2-frame temporal patch folding (duplicating the last frame when odd).
pub fn preprocess_video_rgb8(
    frames: &[&[u8]],
    width: usize,
    height: usize,
    config: &VisionConfig,
) -> Result<PreparedVideo> {
    if frames.is_empty() {
        return Err(LlamaError::format(
            "video preprocessing requires at least one frame",
        ));
    }
    let t_stride = config.temporal_patch_size();
    let grid_t = frames.len().div_ceil(t_stride);
    let mut patches_t0 = Vec::new();
    let mut patches_t1 = Vec::new();
    let mut out_w = 0usize;
    let mut out_h = 0usize;
    let mut grid_w = 0usize;
    let mut grid_h = 0usize;

    for t in 0..grid_t {
        let f0 = frames[t * t_stride];
        let f1 = frames[(t * t_stride + 1).min(frames.len() - 1)];
        let p0 = preprocess_rgb8(f0, width, height, config)?;
        if t == 0 {
            out_w = p0.width;
            out_h = p0.height;
            grid_w = p0.grid_w;
            grid_h = p0.grid_h;
            let total_floats = grid_t * p0.patches.len();
            patches_t0.reserve(total_floats);
            patches_t1.reserve(total_floats);
        }
        let p1 = if std::ptr::eq(f0.as_ptr(), f1.as_ptr()) && f0.len() == f1.len() {
            None
        } else {
            Some(preprocess_rgb8(f1, width, height, config)?)
        };
        patches_t0.extend_from_slice(&p0.patches);
        match p1 {
            Some(p1) => patches_t1.extend_from_slice(&p1.patches),
            None => patches_t1.extend_from_slice(&p0.patches),
        }
    }

    Ok(PreparedVideo {
        width: out_w,
        height: out_h,
        grid_t,
        grid_h,
        grid_w,
        patches_t0,
        patches_t1,
    })
}

/// M-RoPE position ids for the vision graph over `grid_t` temporal slices:
/// 4 planes `[y, x, y, x]` repeated per temporal frame in block-major order.
/// When `grid_t == 1`, matches [`vision_rope_positions`] identically.
pub fn vision_rope_positions_for_video(grid_t: usize, grid_w: usize, grid_h: usize) -> Vec<i32> {
    let per_frame = grid_w * grid_h;
    let total = grid_t * per_frame;
    let single = vision_rope_positions(grid_w, grid_h);
    let mut positions = vec![0i32; total * 4];
    for t in 0..grid_t {
        let dst_off = t * per_frame;
        for plane in 0..4 {
            let src = &single[plane * per_frame..(plane + 1) * per_frame];
            let dst = &mut positions[plane * total + dst_off..plane * total + dst_off + per_frame];
            dst.copy_from_slice(src);
        }
    }
    positions
}

/// Section-major 4-plane 3D M-RoPE position vector for an LLM multimodal span
/// of shape `(grid_t, grid_h, grid_w)` starting at `pos0`:
/// - plane 0 (`t`): `pos0 + t`
/// - plane 1 (`h`): `pos0 + y`
/// - plane 2 (`w`): `pos0 + x`
/// - plane 3: `0` (unused)
///
/// Reduces identically to 2D image M-RoPE (`[pos0, pos0 + y, pos0 + x, 0]`) when `grid_t == 1`.
pub fn mrope_positions_3d(
    pos0: i64,
    offset: usize,
    batch: usize,
    grid_t: usize,
    grid_h: usize,
    grid_w: usize,
) -> Result<Vec<i32>> {
    if grid_t == 0 || grid_h == 0 || grid_w == 0 {
        return Err(LlamaError::format(
            "3D M-RoPE requires non-zero (grid_t, grid_h, grid_w)",
        ));
    }
    let frame_tokens = grid_h
        .checked_mul(grid_w)
        .ok_or_else(|| LlamaError::format("3D M-RoPE frame token count overflows"))?;
    let total_tokens = grid_t
        .checked_mul(frame_tokens)
        .ok_or_else(|| LlamaError::format("3D M-RoPE total token count overflows"))?;
    if offset.checked_add(batch).is_none_or(|end| end > total_tokens) {
        return Err(LlamaError::format(format!(
            "3D M-RoPE slice [{offset}..+{batch}) exceeds {grid_t}x{grid_h}x{grid_w} = {total_tokens} tokens"
        )));
    }
    let clamp = |v: i64| {
        i32::try_from(v).map_err(|_| LlamaError::format("rope position does not fit in i32"))
    };
    let mut planes = vec![0i32; batch * 4];
    for i in 0..batch {
        let token_index = offset + i;
        let t = (token_index / frame_tokens) as i64;
        let rem = token_index % frame_tokens;
        let y = (rem / grid_w) as i64;
        let x = (rem % grid_w) as i64;
        planes[i] = clamp(pos0 + t)?;
        planes[batch + i] = clamp(pos0 + y)?;
        planes[2 * batch + i] = clamp(pos0 + x)?;
        // fourth section stays 0 (unused)
    }
    Ok(planes)
}

/// Next linear M-RoPE position after a 3D `(grid_t, grid_h, grid_w)` span:
/// `pos0 + max(grid_t, grid_h, grid_w)`.
pub fn mrope_next_pos_3d(pos0: i64, grid_t: usize, grid_h: usize, grid_w: usize) -> i64 {
    pos0 + grid_t.max(grid_h).max(grid_w) as i64
}

/// M-RoPE position ids for the vision graph: 4 planes [y, x, y, x] over the
/// block-major patch sequence — port of the clip.cpp position filling.
pub fn vision_rope_positions(grid_w: usize, grid_h: usize) -> Vec<i32> {
    let n = grid_w * grid_h;
    let mut positions = vec![0i32; n * 4];
    let mut ptr = 0usize;
    for y in (0..grid_h).step_by(2) {
        for x in (0..grid_w).step_by(2) {
            for dy in 0..2 {
                for dx in 0..2 {
                    positions[ptr] = (y + dy) as i32;
                    positions[n + ptr] = (x + dx) as i32;
                    positions[2 * n + ptr] = (y + dy) as i32;
                    positions[3 * n + ptr] = (x + dx) as i32;
                    ptr += 1;
                }
            }
        }
    }
    positions
}

/// Row-major patch index for each block-major token position — used to gather
/// interpolated position embeddings into sequence order.
fn block_order_row_indices(grid_w: usize, grid_h: usize) -> Vec<i32> {
    let mut idx = Vec::with_capacity(grid_w * grid_h);
    for by in (0..grid_h).step_by(2) {
        for bx in (0..grid_w).step_by(2) {
            for dy in 0..2 {
                for dx in 0..2 {
                    idx.push(((by + dy) * grid_w + (bx + dx)) as i32);
                }
            }
        }
    }
    idx
}

struct VisionGraph {
    session: VisionSession,
    input_patches: TensorId,
    input_patches_t1: Option<TensorId>,
    input_positions: TensorId,
    input_block_index: TensorId,
    output: TensorId,
    _grid_t: usize,
    _grid_w: usize,
    _grid_h: usize,
}

pub struct VisionTower {
    pub config: VisionConfig,
    weights: LoadedGgufWeights,
    runtime: VisionRuntime,
    execution: VisionExecutionConfig,
    /// One compiled graph per `(grid_t, grid_w, grid_h, temporal_split)` seen,
    /// oldest first in `graph_order`; bounded by `graph_cache_cap` because a
    /// graph session holds its own device mirror of the weights on CUDA and Vulkan.
    graphs: BTreeMap<(usize, usize, usize, bool), VisionGraph>,
    graph_order: VecDeque<(usize, usize, usize, bool)>,
    graph_cache_cap: usize,
}

/// Compiled graphs kept per tower: `MAKEPAD_VISION_GRAPH_CACHE`, default 2
/// (a batch alternating between two page shapes compiles each once).
fn graph_cache_cap() -> usize {
    std::env::var("MAKEPAD_VISION_GRAPH_CACHE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(2)
        .max(1)
}

impl VisionTower {
    /// Load the mmproj GGUF.
    ///
    /// The weights fill the context arena; the context is then switched to
    /// `no_alloc`, so every tensor a graph builds afterwards — inputs and
    /// activations — carries no arena offset and is storage-planned by the
    /// graph session with liveness reuse, the same planner the language
    /// session runs on. A page-sized grid (25k patches) then costs a few
    /// hundred MB of live activations instead of the tens of GB a bump
    /// arena holding every node would.
    ///
    /// Backend: Vulkan on Android; otherwise CUDA when usable, else Metal.
    /// `MAKEPAD_VISION_BACKEND=cuda|metal|vulkan` pins it (and turns a missing backend
    /// into an error rather than a silent fallback).
    pub fn load(path: &str) -> Result<Self> {
        Self::load_with_execution_config(path, VisionExecutionConfig::default())
    }

    pub fn load_with_execution_config(
        path: &str,
        execution: VisionExecutionConfig,
    ) -> Result<Self> {
        let gguf = GgufFile::open(path)?;
        let config = VisionConfig::from_gguf(&gguf)?;
        let layout = GgufWeightLayout::from_tensors(gguf.tensors.iter().cloned())?;
        // Mapped from the file when possible: the GPU backends copy the
        // weights and then drop the mapped pages, so the tower is not held
        // twice (the owned arena is the fallback).
        let mut weights = match layout.map_and_load(&gguf, 0) {
            Some(weights) => weights,
            None => layout.allocate_and_load(&gguf)?,
        };
        weights.ctx.set_no_alloc(true);
        let runtime = Self::select_runtime()?;
        Ok(Self {
            config,
            weights,
            runtime,
            execution,
            graphs: BTreeMap::new(),
            graph_order: VecDeque::new(),
            graph_cache_cap: graph_cache_cap(),
        })
    }

    fn select_runtime() -> Result<VisionRuntime> {
        let pinned = std::env::var("MAKEPAD_VISION_BACKEND").ok();
        match pinned.as_deref() {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Some("vulkan") => Ok(VisionRuntime::Vulkan(Box::new(VulkanExecRuntime::new()?))),
            Some("cuda") => Ok(VisionRuntime::Cuda(Box::new(CudaExecRuntime::new()?))),
            Some("metal") => Ok(VisionRuntime::Metal(
                MetalRuntime::new().map_err(LlamaError::format)?,
            )),
            Some(other) => Err(LlamaError::unsupported(format!(
                "MAKEPAD_VISION_BACKEND '{other}' is unavailable (expected cuda, metal, or vulkan on Linux/Android)"
            ))),
            #[cfg(target_os = "android")]
            None => Ok(VisionRuntime::Vulkan(Box::new(VulkanExecRuntime::new()?))),
            #[cfg(not(target_os = "android"))]
            None => match CudaExecRuntime::new() {
                Ok(cuda) => Ok(VisionRuntime::Cuda(Box::new(cuda))),
                Err(_) => Ok(VisionRuntime::Metal(
                    MetalRuntime::new().map_err(LlamaError::format)?,
                )),
            },
        }
    }

    /// How many compiled patch grids to keep (each holds a device copy of
    /// the weights on CUDA/Vulkan); overrides `MAKEPAD_VISION_GRAPH_CACHE`.
    pub fn set_graph_cache_cap(&mut self, cap: usize) {
        self.graph_cache_cap = cap.max(1);
        while self.graph_order.len() > self.graph_cache_cap {
            if let Some(old) = self.graph_order.pop_front() {
                self.graphs.remove(&old);
            }
        }
    }

    /// Which device this tower is running on.
    pub fn backend(&self) -> VisionBackend {
        match self.runtime {
            VisionRuntime::Metal(_) => VisionBackend::Metal,
            VisionRuntime::Cuda(_) => VisionBackend::Cuda,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            VisionRuntime::Vulkan(_) => VisionBackend::Vulkan,
        }
    }

    /// Human-readable device description, for probe/service logs.
    pub fn device_description(&self) -> String {
        match &self.runtime {
            VisionRuntime::Metal(_) => "metal".to_string(),
            VisionRuntime::Cuda(cuda) => cuda.device_description(),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            VisionRuntime::Vulkan(vulkan) => vulkan.device_description(),
        }
    }

    fn tensor(&self, name: &str) -> Result<TensorId> {
        self.weights.require_tensor_id(name)
    }

    /// Encode a preprocessed image; returns [n_tokens * proj_dim] f32.
    ///
    /// Images of any size may be interleaved: each distinct patch grid gets
    /// its own compiled graph, kept in a small cache (`graph_cache_cap`) —
    /// a session is a device mirror of the weights plus its planned
    /// activations, so the cache bounds memory, and a batch sorted by shape
    /// compiles each grid once.
    pub fn encode(&mut self, image: &PreparedImage) -> Result<Vec<f32>> {
        let key = (1usize, image.grid_w, image.grid_h, false);
        if !self.graphs.contains_key(&key) {
            // Evict BEFORE building: a graph session holds its own device
            // copy of the weights, so building first would hold one more
            // copy than the cap at the peak.
            while self.graph_order.len() >= self.graph_cache_cap {
                if let Some(old) = self.graph_order.pop_front() {
                    self.graphs.remove(&old);
                }
            }
            let graph = self.build_graph(1, image.grid_w, image.grid_h, false)?;
            self.graphs.insert(key, graph);
            self.graph_order.push_back(key);
        }
        let graph = self.graphs.get(&key).unwrap();

        let positions = vision_rope_positions(image.grid_w, image.grid_h);
        let block_index = block_order_row_indices(image.grid_w, image.grid_h);

        let patches_bytes = f32s_as_bytes(&image.patches);
        let positions_bytes = i32s_as_bytes(&positions);
        let block_index_bytes = i32s_as_bytes(&block_index);

        let writes = [
            (graph.input_patches, patches_bytes.as_slice()),
            (graph.input_positions, positions_bytes.as_slice()),
            (graph.input_block_index, block_index_bytes.as_slice()),
        ];
        graph.session.execute(&self.weights.ctx, &writes, graph.output)
    }

    /// Encode a preprocessed multi-frame video; returns `[n_tokens * proj_dim]` f32
    /// in `(t, h, w)` token order ready for [`crate::LlamaSession::append_video_embeddings`].
    pub fn encode_video(&mut self, video: &PreparedVideo) -> Result<Vec<f32>> {
        if video.grid_t == 0 || video.grid_w == 0 || video.grid_h == 0 {
            return Err(LlamaError::format("video grid dimensions must be non-zero"));
        }
        let key = (video.grid_t, video.grid_w, video.grid_h, true);
        if !self.graphs.contains_key(&key) {
            while self.graph_order.len() >= self.graph_cache_cap {
                if let Some(old) = self.graph_order.pop_front() {
                    self.graphs.remove(&old);
                }
            }
            let graph = self.build_graph(video.grid_t, video.grid_w, video.grid_h, true)?;
            self.graphs.insert(key, graph);
            self.graph_order.push_back(key);
        }
        let graph = self.graphs.get(&key).unwrap();
        let input_patches_t1 = graph
            .input_patches_t1
            .ok_or_else(|| LlamaError::format("video vision graph is missing patches_t1 input"))?;

        let positions = vision_rope_positions_for_video(video.grid_t, video.grid_w, video.grid_h);
        let frame_block_index = block_order_row_indices(video.grid_w, video.grid_h);
        let mut block_index = Vec::with_capacity(video.n_patches());
        for _ in 0..video.grid_t {
            block_index.extend_from_slice(&frame_block_index);
        }

        let patches_t0_bytes = f32s_as_bytes(&video.patches_t0);
        let patches_t1_bytes = f32s_as_bytes(&video.patches_t1);
        let positions_bytes = i32s_as_bytes(&positions);
        let block_index_bytes = i32s_as_bytes(&block_index);

        let writes = [
            (graph.input_patches, patches_t0_bytes.as_slice()),
            (input_patches_t1, patches_t1_bytes.as_slice()),
            (graph.input_positions, positions_bytes.as_slice()),
            (graph.input_block_index, block_index_bytes.as_slice()),
        ];
        graph.session.execute(&self.weights.ctx, &writes, graph.output)
    }

    fn build_graph(
        &mut self,
        grid_t: usize,
        grid_w: usize,
        grid_h: usize,
        temporal_split: bool,
    ) -> Result<VisionGraph> {
        let cfg = self.config.clone();
        // Metal's maskless flash kernel takes f16 K/V; the others take f32.
        let kv_f16 = matches!(self.runtime, VisionRuntime::Metal(_));
        let frame_patches = grid_w * grid_h;
        let n_patches = grid_t * frame_patches;
        let n_embd = cfg.n_embd as i64;
        let n_heads = cfg.n_heads as i64;
        let d_head = cfg.head_dim() as i64;
        let patch_len = (3 * cfg.patch_size * cfg.patch_size) as i64;
        let n = n_patches as i64;
        let n_frame = frame_patches as i64;
        let eps = cfg.eps;

        let w_patch0 = self.tensor("v.patch_embd.weight")?;
        let w_patch1 = self.tensor("v.patch_embd.weight.1")?;
        let b_patch = self.tensor("v.patch_embd.bias")?;
        let pos_embd = self.tensor("v.position_embd.weight")?;
        let post_ln_w = self.tensor("v.post_ln.weight")?;
        let post_ln_b = self.tensor("v.post_ln.bias")?;
        let mm0_w = self.tensor("mm.0.weight")?;
        let mm0_b = self.tensor("mm.0.bias")?;
        let mm2_w = self.tensor("mm.2.weight")?;
        let mm2_b = self.tensor("mm.2.bias")?;

        let ctx = &mut self.weights.ctx;
        let a = BufferUsage::Activations;
        let err = LlamaError::format;

        let input_patches = ctx
            .new_named_tensor(
                "vision.inp_patches",
                TensorType::F32,
                2,
                &[patch_len, n],
                a,
            )
            .map_err(err)?;
        let input_patches_t1 = if temporal_split {
            Some(
                ctx.new_named_tensor(
                    "vision.inp_patches_t1",
                    TensorType::F32,
                    2,
                    &[patch_len, n],
                    a,
                )
                .map_err(err)?,
            )
        } else {
            None
        };
        let input_positions = ctx
            .new_named_tensor("vision.inp_positions", TensorType::I32, 1, &[n * 4], a)
            .map_err(err)?;
        let input_block_index = ctx
            .new_named_tensor("vision.inp_block_index", TensorType::I32, 1, &[n], a)
            .map_err(err)?;

        // patchify: for still images both temporal conv kernels apply to the
        // same frame; for video, w0 applies to frame 2*t and w1 to frame 2*t+1.
        let w0 = ctx.reshape(w_patch0, &[patch_len, n_embd]).map_err(err)?;
        let w1 = ctx.reshape(w_patch1, &[patch_len, n_embd]).map_err(err)?;
        let e0 = ctx.mul_mat(w0, input_patches, a).map_err(err)?;
        let e1 = ctx
            .mul_mat(w1, input_patches_t1.unwrap_or(input_patches), a)
            .map_err(err)?;
        let mut cur = ctx.binary_like_a(Op::Add, e0, e1, a).map_err(err)?;
        cur = ctx.binary_like_a(Op::Add, cur, b_patch, a).map_err(err)?;

        // learned position embeddings, bilinearly interpolated from the native
        // grid, gathered into block-major sequence order (repeated per temporal slice)
        {
            let n_per_side = {
                let t = ctx
                    .tensor(pos_embd)
                    .ok_or_else(|| LlamaError::format("missing position embedding tensor"))?;
                (t.ne[1] as f64).sqrt() as i64
            };
            let mut pos = pos_embd;
            if n_per_side != grid_w as i64 || n_per_side != grid_h as i64 {
                pos = ctx
                    .reshape(pos, &[n_embd, n_per_side, n_per_side])
                    .map_err(err)?;
                pos = ctx.permute(pos, [2, 0, 1, 3]).map_err(err)?;
                pos = ctx
                    .cont_3d(pos, n_per_side, n_per_side, n_embd)
                    .map_err(err)?;
                pos = ctx
                    .upscale_ext(
                        pos,
                        grid_w as i64,
                        grid_h as i64,
                        n_embd,
                        1,
                        ScaleMode::Bilinear,
                        false,
                        true,
                        a,
                    )
                    .map_err(err)?;
                pos = ctx.permute(pos, [1, 2, 0, 3]).map_err(err)?;
                pos = ctx.cont_2d(pos, n_embd, n_frame).map_err(err)?;
            }
            let pos_seq = ctx.get_rows(pos, input_block_index, a).map_err(err)?;
            cur = ctx.binary_like_a(Op::Add, cur, pos_seq, a).map_err(err)?;
        }
        ctx.set_tensor_name(cur, "vision.inp_pos_emb").map_err(err)?;

        let scale = 1.0 / (d_head as f32).sqrt();
        let rope_sections = [(d_head / 4) as i32; 4];

        for il in 0..cfg.n_layers {
            let name = |suffix: &str| format!("v.blk.{il}.{suffix}");
            let ln1_w = self_tensor(&self.weights, &name("ln1.weight"))?;
            let ln1_b = self_tensor(&self.weights, &name("ln1.bias"))?;
            let ln2_w = self_tensor(&self.weights, &name("ln2.weight"))?;
            let ln2_b = self_tensor(&self.weights, &name("ln2.bias"))?;
            let qkv_w = self_tensor(&self.weights, &name("attn_qkv.weight"))?;
            let qkv_b = self_tensor(&self.weights, &name("attn_qkv.bias"))?;
            let out_w = self_tensor(&self.weights, &name("attn_out.weight"))?;
            let out_b = self_tensor(&self.weights, &name("attn_out.bias"))?;
            let up_w = self_tensor(&self.weights, &name("ffn_up.weight"))?;
            let up_b = self_tensor(&self.weights, &name("ffn_up.bias"))?;
            let down_w = self_tensor(&self.weights, &name("ffn_down.weight"))?;
            let down_b = self_tensor(&self.weights, &name("ffn_down.bias"))?;

            let ctx = &mut self.weights.ctx;
            let residual = cur;

            // ln1 (LayerNorm with weight + bias)
            let mut x = ctx.norm_eps(cur, eps, a).map_err(err)?;
            x = ctx.binary_like_a(Op::Mul, x, ln1_w, a).map_err(err)?;
            x = ctx.binary_like_a(Op::Add, x, ln1_b, a).map_err(err)?;

            // fused qkv, split via weight/bias row slices
            let (q, k, v) = {
                let row_bytes_w = weight_row_bytes(ctx, qkv_w)?;
                let bias_elem_bytes = 4usize; // qkv bias is f32
                let mut parts = Vec::with_capacity(3);
                for part in 0..3 {
                    let w = ctx
                        .view_2d(
                            qkv_w,
                            n_embd,
                            n_embd,
                            row_bytes_w,
                            part * n_embd as usize * row_bytes_w,
                        )
                        .map_err(err)?;
                    let b = ctx
                        .view_1d(qkv_b, n_embd, part * n_embd as usize * bias_elem_bytes)
                        .map_err(err)?;
                    let mut p = ctx.mul_mat(w, x, a).map_err(err)?;
                    p = ctx.binary_like_a(Op::Add, p, b, a).map_err(err)?;
                    parts.push(p);
                }
                (parts[0], parts[1], parts[2])
            };

            // [n_embd, n] -> [d_head, n_heads, n], 2D vision rope on q/k
            let q3 = ctx.reshape(q, &[d_head, n_heads, n]).map_err(err)?;
            let k3 = ctx.reshape(k, &[d_head, n_heads, n]).map_err(err)?;
            let v3 = ctx.reshape(v, &[d_head, n_heads, n]).map_err(err)?;
            let q3 = ctx
                .rope_multi(
                    q3,
                    input_positions,
                    None,
                    (d_head / 2) as i32,
                    rope_sections,
                    GGML_ROPE_TYPE_VISION,
                    32768,
                    10000.0,
                    1.0,
                    0.0,
                    1.0,
                    32.0,
                    1.0,
                    a,
                )
                .map_err(err)?;
            let k3 = ctx
                .rope_multi(
                    k3,
                    input_positions,
                    None,
                    (d_head / 2) as i32,
                    rope_sections,
                    GGML_ROPE_TYPE_VISION,
                    32768,
                    10000.0,
                    1.0,
                    0.0,
                    1.0,
                    32.0,
                    1.0,
                    a,
                )
                .map_err(err)?;

            // full bidirectional attention (no mask)
            let q_p = ctx.permute(q3, [0, 2, 1, 3]).map_err(err)?;
            let k_p = ctx.permute(k3, [0, 2, 1, 3]).map_err(err)?;
            let v_p = ctx.permute(v3, [0, 2, 1, 3]).map_err(err)?;
            let attn = if kv_f16 {
                // f16 K/V — the Metal path.
                let k_h = new_f16_like(ctx, k_p, &[d_head, n, n_heads, 1])?;
                let k_h = ctx.cpy(k_p, k_h, a).map_err(err)?;
                let v_h = new_f16_like(ctx, v_p, &[d_head, n, n_heads, 1])?;
                let v_h = ctx.cpy(v_p, v_h, a).map_err(err)?;
                let attn = ctx
                    .flash_attn_ext(q_p, k_h, v_h, None, scale, 0.0, 0.0, a)
                    .map_err(err)?;
                ctx.flash_attn_ext_set_prec(attn, Prec::F32).map_err(err)?;
                ctx.reshape(attn, &[n_embd, n]).map_err(err)?
            } else {
                // f32 K/V — routes to the backend's maskless kernel.
                // Contiguous copies because that path reads plain strides.
                let k_c = ctx.cont_3d(k_p, d_head, n, n_heads).map_err(err)?;
                let v_c = ctx.cont_3d(v_p, d_head, n, n_heads).map_err(err)?;
                let attn = ctx
                    .flash_attn_ext(q_p, k_c, v_c, None, scale, 0.0, 0.0, a)
                    .map_err(err)?;
                ctx.flash_attn_ext_set_prec(attn, Prec::F32).map_err(err)?;
                ctx.reshape(attn, &[n_embd, n]).map_err(err)?
            };

            let mut o = ctx.mul_mat(out_w, attn, a).map_err(err)?;
            o = ctx.binary_like_a(Op::Add, o, out_b, a).map_err(err)?;
            cur = ctx.binary_like_a(Op::Add, o, residual, a).map_err(err)?;

            // ln2 + ffn
            let residual2 = cur;
            let mut f = ctx.norm_eps(cur, eps, a).map_err(err)?;
            f = ctx.binary_like_a(Op::Mul, f, ln2_w, a).map_err(err)?;
            f = ctx.binary_like_a(Op::Add, f, ln2_b, a).map_err(err)?;
            f = ctx.mul_mat(up_w, f, a).map_err(err)?;
            f = ctx.binary_like_a(Op::Add, f, up_b, a).map_err(err)?;
            f = ctx.unary(f, UnaryOp::Gelu, a).map_err(err)?;
            f = ctx.mul_mat(down_w, f, a).map_err(err)?;
            f = ctx.binary_like_a(Op::Add, f, down_b, a).map_err(err)?;
            cur = ctx.binary_like_a(Op::Add, f, residual2, a).map_err(err)?;
            ctx.set_tensor_name(cur, &format!("vision.blk{il}.out"))
                .map_err(err)?;
        }

        let ctx = &mut self.weights.ctx;

        // post layernorm
        cur = ctx.norm_eps(cur, eps, a).map_err(err)?;
        cur = ctx.binary_like_a(Op::Mul, cur, post_ln_w, a).map_err(err)?;
        cur = ctx.binary_like_a(Op::Add, cur, post_ln_b, a).map_err(err)?;

        // merger: concat each 2x2 block (4 consecutive tokens) then 2-layer MLP
        let merge = (cfg.n_merge * cfg.n_merge) as i64;
        cur = ctx.reshape(cur, &[n_embd * merge, n / merge]).map_err(err)?;
        cur = ctx.mul_mat(mm0_w, cur, a).map_err(err)?;
        cur = ctx.binary_like_a(Op::Add, cur, mm0_b, a).map_err(err)?;
        cur = ctx.unary(cur, UnaryOp::Gelu, a).map_err(err)?;
        cur = ctx.mul_mat(mm2_w, cur, a).map_err(err)?;
        cur = ctx.binary_like_a(Op::Add, cur, mm2_b, a).map_err(err)?;
        ctx.set_tensor_name(cur, "vision.output").map_err(err)?;

        let mut graph = Graph::new();
        graph
            .build_forward_expand(&self.weights.ctx, cur)
            .map_err(err)?;
        if std::env::var_os("MAKEPAD_VISION_DUMP_GRAPH").is_some() {
            for (index, &id) in graph.nodes.iter().enumerate() {
                let t = &self.weights.ctx.tensors()[id];
                let sources: Vec<_> = t.src.iter().flatten().map(|&sid| {
                    let s = &self.weights.ctx.tensors()[sid];
                    format!("{sid}:{} ne={:?} nb={:?}", s.desc.ty.name(), s.ne, s.nb)
                }).collect();
                eprintln!("vision.node {index} id={id} {:?} {} ne={:?} nb={:?} src=[{}] {}",
                    t.op, t.desc.ty.name(), t.ne, t.nb, sources.join("; "), t.name().unwrap_or(""));
            }
        }
        let session = VisionSession::new(&self.runtime, &self.weights.ctx, &graph, cur, self.execution)?;

        Ok(VisionGraph {
            session,
            input_patches,
            input_patches_t1,
            input_positions,
            input_block_index,
            output: cur,
            _grid_t: grid_t,
            _grid_w: grid_w,
            _grid_h: grid_h,
        })
    }
}

// ---- Gemma 4 (projector "gemma4v") ----
//
// A separate tower: RMS norms before and after each half block, weighted Q/K
// norms and a weightless V norm with unscaled attention, a gated GELU MLP,
// rope with x in the first half of each head and y in the second, positions
// added from one table per axis, 3x3 average pooling and a single projection.
// The E4B file also carries the input and output ranges its linears clamp to.

const GEMMA4_PATCH_EMBD: &str = "v.patch_embd.weight";
const GEMMA4_POSITION_EMBD: &str = "v.position_embd.weight";
const GEMMA4_PROJECTION: &str = "mm.input_projection.weight";
const GEMMA4_STD_BIAS: &str = "v.std_bias";
const GEMMA4_STD_SCALE: &str = "v.std_scale";
const GEMMA4_LINEARS: [&str; 7] =
    ["attn_q", "attn_k", "attn_v", "attn_out", "ffn_gate", "ffn_up", "ffn_down"];
const GEMMA4_RANGES: [&str; 4] = ["input_min", "input_max", "output_min", "output_max"];
/// Patches per side of the square that becomes one token.
const GEMMA4_POOL: usize = 3;
const GEMMA4_ROPE_THETA: f32 = 100.0;
/// Working memory to prepare one picture. The released towers need about 70 MB
/// for their largest token count, and more for a tall source.
const GEMMA4_MAX_PICTURE_BYTES: usize = 1 << 30;

/// The `clip.vision` part of a Gemma 4 mmproj file.
#[derive(Clone, Debug, PartialEq)]
pub struct Gemma4VisionConfig {
    pub patch_size: usize,
    pub n_embd: usize,
    pub n_ffn: usize,
    pub n_layers: usize,
    pub n_heads: usize,
    pub proj_dim: usize,
    pub eps: f32,
    /// Rows of each axis of the position table.
    pub positions: usize,
    /// Whether pooled rows are standardized before the projection.
    pub standardize: bool,
    /// Upper bound on the tokens of one picture. Fewer tokens encode and
    /// prefill faster and see less detail; 280 is the model's default.
    pub max_tokens: usize,
}

impl Gemma4VisionConfig {
    /// Reads the configuration and checks that every tensor the tower needs is
    /// there in its expected shape, and that none is unknown.
    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let projector = required_string(gguf, "clip.vision.projector_type")?;
        if projector != "gemma4v" {
            return Err(LlamaError::unsupported(format!(
                "clip.vision.projector_type is '{projector}', expected 'gemma4v'"
            )));
        }
        if required_f32_3(gguf, "clip.vision.image_mean")? != [0.0; 3]
            || required_f32_3(gguf, "clip.vision.image_std")? != [1.0; 3]
        {
            return Err(LlamaError::unsupported("gemma4v pictures use mean 0 and deviation 1"));
        }
        let config = Self {
            patch_size: required_usize(gguf, "clip.vision.patch_size")?,
            n_embd: required_usize(gguf, "clip.vision.embedding_length")?,
            n_ffn: required_usize(gguf, "clip.vision.feed_forward_length")?,
            n_layers: required_usize(gguf, "clip.vision.block_count")?,
            n_heads: required_usize(gguf, "clip.vision.attention.head_count")?,
            proj_dim: required_usize(gguf, "clip.vision.projection_dim")?,
            eps: optional_f32(gguf, "clip.vision.attention.layer_norm_epsilon")?.unwrap_or(1e-6),
            positions: gguf.require_tensor(GEMMA4_POSITION_EMBD)?.dimensions.get(1).copied().unwrap_or(0) as usize,
            standardize: gguf.get_tensor(GEMMA4_STD_SCALE).is_some(),
            max_tokens: 280,
        };
        config.check_sizes()?;
        if config.n_embd % config.n_heads != 0 || config.head_dim() % 4 != 0 {
            return Err(LlamaError::format(format!(
                "gemma4v width {} does not split into {} heads with a 2D rope",
                config.n_embd, config.n_heads
            )));
        }
        config.check_tensors(gguf)?;
        Ok(config)
    }

    /// Bounds what the file claims before any of it sizes an allocation.
    fn check_sizes(&self) -> Result<()> {
        check_ranges("gemma4v", [
            ("patch_size", self.patch_size as u64, 1..=128),
            ("embedding_length", self.n_embd as u64, 1..=MAX_WIDTH),
            ("feed_forward_length", self.n_ffn as u64, 1..=MAX_WIDTH),
            ("block_count", self.n_layers as u64, 1..=MAX_LAYERS),
            ("attention.head_count", self.n_heads as u64, 1..=self.n_embd as u64),
            ("projection_dim", self.proj_dim as u64, 1..=MAX_WIDTH),
            ("position table rows", self.positions as u64, 1..=MAX_WIDTH),
        ])?;
        if !(self.eps.is_finite() && self.eps > 0.0) {
            return Err(LlamaError::format(format!("gemma4v layer_norm_epsilon is {}", self.eps)));
        }
        Ok(())
    }

    pub fn head_dim(&self) -> usize {
        self.n_embd / self.n_heads
    }

    /// Pixels per side of one token.
    fn token_pixels(&self) -> usize {
        self.patch_size * GEMMA4_POOL
    }

    fn tensor_shapes(&self) -> BTreeMap<String, Vec<usize>> {
        let (d, head) = (self.n_embd, self.head_dim());
        let mut shapes = BTreeMap::from([
            (GEMMA4_PATCH_EMBD.into(), vec![self.patch_size, self.patch_size, 3, d]),
            (GEMMA4_POSITION_EMBD.into(), vec![d, self.positions, 2]),
            (GEMMA4_PROJECTION.into(), vec![d, self.proj_dim]),
        ]);
        if self.standardize {
            shapes.insert(GEMMA4_STD_BIAS.into(), vec![d]);
            shapes.insert(GEMMA4_STD_SCALE.into(), vec![d]);
        }
        for il in 0..self.n_layers {
            for name in ["ln1", "attn_post_norm", "ln2", "ffn_post_norm"] {
                shapes.insert(format!("v.blk.{il}.{name}.weight"), vec![d]);
            }
            for name in ["attn_q_norm", "attn_k_norm"] {
                shapes.insert(format!("v.blk.{il}.{name}.weight"), vec![head]);
            }
            for name in GEMMA4_LINEARS {
                let shape = match name {
                    "ffn_gate" | "ffn_up" => vec![d, self.n_ffn],
                    "ffn_down" => vec![self.n_ffn, d],
                    _ => vec![d, d],
                };
                shapes.insert(format!("v.blk.{il}.{name}.weight"), shape);
            }
        }
        shapes
    }

    fn check_tensors(&self, gguf: &GgufFile) -> Result<()> {
        let shapes = self.tensor_shapes();
        for (name, shape) in &shapes {
            let tensor = gguf.require_tensor(name)?;
            if !tensor.dimensions.iter().map(|&n| n as usize).eq(shape.iter().copied()) {
                return Err(LlamaError::format(format!(
                    "tensor {name} has shape {:?}, expected {shape:?}",
                    tensor.dimensions
                )));
            }
            let is_linear = shape.len() == 2;
            let known = matches!(tensor.tensor_type, TensorType::F32)
                || is_linear && matches!(tensor.tensor_type, TensorType::F16 | TensorType::BF16);
            if !known {
                return Err(LlamaError::unsupported(format!("tensor {name} is stored as {}", tensor.tensor_type.name())));
            }
        }
        let is_range = |name: &str| {
            GEMMA4_RANGES.iter().any(|range| {
                name.strip_suffix(range)
                    .and_then(|stem| stem.strip_suffix('.'))
                    .is_some_and(|stem| shapes.contains_key(&format!("{stem}.weight")))
            })
        };
        for tensor in gguf.tensors.iter().filter(|t| is_gemma4_vision_tensor(&t.name)) {
            if !shapes.contains_key(&tensor.name) && !is_range(&tensor.name) {
                return Err(LlamaError::unsupported(format!("unknown gemma4v tensor {}", tensor.name)));
            }
        }
        Ok(())
    }

    /// Token grid `(width, height)` of a picture: the largest multiple of a
    /// token's pixels that keeps the aspect ratio within `max_tokens`. Small
    /// pictures are scaled up.
    pub fn token_grid(&self, width: usize, height: usize) -> Result<(usize, usize)> {
        if width == 0 || height == 0 || self.max_tokens == 0 {
            return Err(LlamaError::format("a picture and its token limit must not be empty"));
        }
        let side = self.token_pixels() as f64;
        let budget = self.max_tokens as f64 * side * side;
        let scale = (budget / (width as f64 * height as f64)).sqrt();
        let fit = |n: usize| (scale * n as f64 / side).floor() as usize;
        let long = |a: usize, b: usize| (a / b).clamp(1, self.max_tokens);
        let (w, h) = match (fit(width), fit(height)) {
            (0, _) => (1, long(height, width)),
            (_, 0) => (long(width, height), 1),
            grid => grid,
        };
        if w.max(h) * GEMMA4_POOL > self.positions {
            return Err(LlamaError::format(format!(
                "a {w}x{h} token picture is outside the {} row position table",
                self.positions
            )));
        }
        Ok((w, h))
    }

    /// Working memory to resize, cut and upload a picture, or `None` if it
    /// overflows.
    fn picture_bytes(&self, (sw, sh): (usize, usize), (tw, th): (usize, usize)) -> Option<usize> {
        // The resized bytes, their F32 patches and the upload copy of those, and
        // the F32 pass of the resize, as wide as the result and as tall as the
        // source.
        let pixels = [(th, 1), (th, 4), (th, 4), (sh, 4)].into_iter().try_fold(0usize, |sum, (lines, size)| {
            tw.checked_mul(lines)?.checked_mul(3 * size)?.checked_add(sum)
        })?;
        // A column and a row index for each patch, and their upload copies.
        let patches = (tw / self.patch_size).checked_mul(th / self.patch_size)?;
        pixels
            .checked_add(patches.checked_mul(4 * std::mem::size_of::<i32>())?)?
            .checked_add(filter_table_bytes(sw, tw)?)?
            .checked_add(filter_table_bytes(sh, th)?)
    }

    /// Resize and cut an interleaved RGB8 picture into patches.
    fn prepare(&self, rgb: &[u8], width: usize, height: usize) -> Result<Gemma4Patches> {
        if width.checked_mul(height).and_then(|n| n.checked_mul(3)) != Some(rgb.len()) {
            return Err(LlamaError::format(format!(
                "a {width}x{height} RGB picture does not have {} bytes",
                rgb.len()
            )));
        }
        let (tokens_w, tokens_h) = self.token_grid(width, height)?;
        let patch = self.patch_size;
        let (tw, th) = (tokens_w * self.token_pixels(), tokens_h * self.token_pixels());
        let bytes = self.picture_bytes((width, height), (tw, th));
        if bytes.is_none_or(|bytes| bytes > GEMMA4_MAX_PICTURE_BYTES) {
            return Err(LlamaError::format(format!(
                "a {width}x{height} picture resized to {tw}x{th} needs more than {GEMMA4_MAX_PICTURE_BYTES} bytes"
            )));
        }
        let pixels = resize_bicubic_u8(rgb, width, height, tw, th);
        let count = tokens_w * tokens_h * GEMMA4_POOL * GEMMA4_POOL;
        let mut patches = Vec::with_capacity(count * 3 * patch * patch);
        let (mut columns, mut rows) = (Vec::with_capacity(count), Vec::with_capacity(count));
        // The nine patches of a token are consecutive, so pooling is a reshape.
        for block in 0..tokens_w * tokens_h {
            for cell in 0..GEMMA4_POOL * GEMMA4_POOL {
                let x = block % tokens_w * GEMMA4_POOL + cell % GEMMA4_POOL;
                let y = block / tokens_w * GEMMA4_POOL + cell / GEMMA4_POOL;
                columns.push(x as i32);
                rows.push(y as i32);
                for channel in 0..3 {
                    for py in y * patch..(y + 1) * patch {
                        let line = 3 * (py * tw + x * patch) + channel;
                        patches.extend((0..patch).map(|i| f32::from(pixels[line + 3 * i]) / 127.5 - 1.0));
                    }
                }
            }
        }
        Ok(Gemma4Patches { patches, columns, rows, tokens_w, tokens_h })
    }
}

fn is_gemma4_vision_tensor(name: &str) -> bool {
    name.starts_with("v.") || name.starts_with("mm.") && !name.starts_with("mm.a.")
}

/// Patches in token order, one `(channel, y, x)` row each.
struct Gemma4Patches {
    patches: Vec<f32>,
    columns: Vec<i32>,
    rows: Vec<i32>,
    tokens_w: usize,
    tokens_h: usize,
}

/// Upper bound of the filter windows [`resize_bicubic_u8`] builds for one axis:
/// a list entry and F32 weights per output sample, and one window in F64.
fn filter_table_bytes(from: usize, to: usize) -> Option<usize> {
    // A window is four inputs wide, or four output samples when shrinking.
    let window = from.max(to).checked_mul(4)?.div_ceil(to).checked_add(1)?.min(from);
    let entry = window.checked_mul(4)?.checked_add(std::mem::size_of::<(usize, Vec<f32>)>())?;
    to.checked_mul(entry)?.checked_add(window.checked_mul(8)?)
}

/// Bicubic resize with a filter that widens when shrinking.
fn resize_bicubic_u8(src: &[u8], sw: usize, sh: usize, tw: usize, th: usize) -> Vec<u8> {
    // For each output sample its first input and that window's weights.
    fn windows(from: usize, to: usize) -> Vec<(usize, Vec<f32>)> {
        let cubic = |x: f64| {
            const A: f64 = -0.5;
            let x = x.abs();
            if x < 1.0 {
                ((A + 2.0) * x - (A + 3.0)) * x * x + 1.0
            } else if x < 2.0 {
                (((x - 5.0) * x + 8.0) * x - 4.0) * A
            } else {
                0.0
            }
        };
        let step = from as f64 / to as f64;
        let widen = step.max(1.0);
        (0..to)
            .map(|i| {
                let center = (i as f64 + 0.5) * step;
                let first = (center - 2.0 * widen + 0.5).max(0.0) as usize;
                let last = ((center + 2.0 * widen + 0.5) as usize).min(from);
                let weights: Vec<f64> =
                    (first..last).map(|j| cubic((j as f64 + 0.5 - center) / widen)).collect();
                let sum: f64 = weights.iter().sum();
                (first, weights.iter().map(|w| (w / sum) as f32).collect())
            })
            .collect()
    }
    let across = windows(sw, tw);
    let mut wide = vec![0f32; tw * sh * 3];
    for (line, out) in src.chunks_exact(sw * 3).zip(wide.chunks_exact_mut(tw * 3)) {
        for ((first, weights), pixel) in across.iter().zip(out.chunks_exact_mut(3)) {
            for (w, rgb) in weights.iter().zip(line[first * 3..].chunks_exact(3)) {
                for (sum, &c) in pixel.iter_mut().zip(rgb) {
                    *sum += w * f32::from(c);
                }
            }
        }
    }
    let mut out = Vec::with_capacity(tw * th * 3);
    let mut sums = vec![0f32; tw * 3];
    for (first, weights) in windows(sh, th) {
        sums.fill(0.0);
        for (w, line) in weights.iter().zip(wide[first * tw * 3..].chunks_exact(tw * 3)) {
            for (sum, c) in sums.iter_mut().zip(line) {
                *sum += w * c;
            }
        }
        out.extend(sums.iter().map(|&v| v.round().clamp(0.0, 255.0) as u8));
    }
    out
}

/// A linear without bias and the ranges its input and output clamp to.
#[derive(Clone, Copy)]
struct Gemma4Linear {
    weight: TensorId,
    ranges: Option<[f32; 4]>,
}

impl Gemma4Linear {
    fn load(gguf: &GgufFile, weights: &LoadedGgufWeights, stem: &str) -> Result<Self> {
        let mut ranges = [0f32; 4];
        let mut found = 0;
        for (value, range) in ranges.iter_mut().zip(GEMMA4_RANGES) {
            let name = format!("{stem}.{range}");
            if gguf.get_tensor(&name).is_none() {
                continue;
            }
            *value = match bytes_to_f32s(&gguf.read_tensor_bytes(&name)?)[..] {
                [bound] if gguf.require_tensor(&name)?.tensor_type == TensorType::F32 && !bound.is_nan() => bound,
                _ => return Err(LlamaError::format(format!("tensor {name} is not one F32 bound"))),
            };
            found += 1;
        }
        if !matches!(found, 0 | 4) || ranges[0] > ranges[1] || ranges[2] > ranges[3] {
            return Err(LlamaError::format(format!("{stem} has an incomplete or inverted clamp range")));
        }
        Ok(Self {
            weight: weights.require_tensor_id(&format!("{stem}.weight"))?,
            ranges: (found == 4).then_some(ranges),
        })
    }

    fn apply(&self, ctx: &mut Context, mut x: TensorId) -> std::result::Result<TensorId, String> {
        let a = BufferUsage::Activations;
        if let Some([min, max, ..]) = self.ranges {
            x = ctx.clamp(x, min, max, a)?;
        }
        x = ctx.mul_mat(self.weight, x, a)?;
        if let Some([.., min, max]) = self.ranges {
            x = ctx.clamp(x, min, max, a)?;
        }
        Ok(x)
    }
}

struct Gemma4Graph {
    session: VisionSession,
    patches: TensorId,
    columns: TensorId,
    rows: TensorId,
    output: TensorId,
}

/// The Gemma 4 vision tower. Its graph depends on the patch count only, so
/// every camera frame of one size runs the same compiled graph.
pub struct Gemma4VisionTower {
    pub config: Gemma4VisionConfig,
    weights: LoadedGgufWeights,
    layers: Vec<[Gemma4Linear; 7]>,
    runtime: VisionRuntime,
    /// The compiled graph of the last patch count.
    graph: Option<(usize, Gemma4Graph)>,
    /// Descriptors in the weight context; those after them are the graph's.
    weight_tensors: usize,
}

impl Gemma4VisionTower {
    /// Load the vision half of a Gemma 4 mmproj file. The backend is chosen as
    /// for [`VisionTower::load`].
    pub fn load(path: &str) -> Result<Self> {
        let gguf = GgufFile::open(path)?;
        let config = Gemma4VisionConfig::from_gguf(&gguf)?;
        let layout = GgufWeightLayout::from_tensors(
            gguf.tensors.iter().filter(|t| is_gemma4_vision_tensor(&t.name) && t.name.ends_with("weight")
                || matches!(t.name.as_str(), GEMMA4_STD_BIAS | GEMMA4_STD_SCALE)).cloned(),
        )?;
        let mut weights = match layout.map_and_load(&gguf, 0) {
            Some(weights) => weights,
            None => layout.allocate_and_load(&gguf)?,
        };
        weights.ctx.set_no_alloc(true);
        let mut layers = Vec::with_capacity(config.n_layers);
        for il in 0..config.n_layers {
            let mut linears = Vec::with_capacity(GEMMA4_LINEARS.len());
            for name in GEMMA4_LINEARS {
                linears.push(Gemma4Linear::load(&gguf, &weights, &format!("v.blk.{il}.{name}"))?);
            }
            layers.push(linears.try_into().map_err(|_| LlamaError::format("gemma4v layer is incomplete"))?);
        }
        let weight_tensors = weights.ctx.tensors().len();
        Ok(Self { config, weights, layers, runtime: VisionTower::select_runtime()?, graph: None, weight_tensors })
    }

    /// Encode an interleaved RGB8 picture into rows for
    /// [`crate::LlamaSession::append_gemma4_prompt`].
    pub fn encode_rgb8(&mut self, rgb: &[u8], width: usize, height: usize) -> Result<Gemma4Image> {
        let input = self.config.prepare(rgb, width, height)?;
        let count = input.rows.len();
        if self.graph.as_ref().is_none_or(|(n, _)| *n != count) {
            // Drop the old graph first: on CUDA it owns a copy of the weights.
            self.graph = None;
            self.weights.ctx.truncate_tensors(self.weight_tensors);
            self.graph = Some((count, self.build_graph(count)?));
        }
        let Some((_, graph)) = &self.graph else {
            return Err(LlamaError::format("the gemma4v graph is missing"));
        };
        let writes = [
            (graph.patches, &f32s_as_bytes(&input.patches)[..]),
            (graph.columns, &i32s_as_bytes(&input.columns)[..]),
            (graph.rows, &i32s_as_bytes(&input.rows)[..]),
        ];
        let embeddings = graph.session.execute(&self.weights.ctx, &writes, graph.output)?;
        if embeddings.iter().any(|x| !x.is_finite()) {
            return Err(LlamaError::format("the gemma4v tower produced a non-finite embedding"));
        }
        Ok(Gemma4Image { embeddings, tokens_w: input.tokens_w, tokens_h: input.tokens_h })
    }

    fn build_graph(&mut self, count: usize) -> Result<Gemma4Graph> {
        let c = self.config.clone();
        let kv_f16 = matches!(self.runtime, VisionRuntime::Metal(_));
        let a = BufferUsage::Activations;
        let (d, heads, head) = (c.n_embd as i64, c.n_heads as i64, c.head_dim() as i64);
        let (n, patch_len) = (count as i64, (3 * c.patch_size * c.patch_size) as i64);
        let pool = (GEMMA4_POOL * GEMMA4_POOL) as i64;
        let id = |name: &str| self.weights.require_tensor_id(name);
        let (patch_embd, positions) = (id(GEMMA4_PATCH_EMBD)?, id(GEMMA4_POSITION_EMBD)?);
        let projection = id(GEMMA4_PROJECTION)?;
        let standardize =
            if c.standardize { Some((id(GEMMA4_STD_BIAS)?, id(GEMMA4_STD_SCALE)?)) } else { None };
        let mut norms = Vec::with_capacity(c.n_layers);
        for il in 0..c.n_layers {
            let norm = |name: &str| id(&format!("v.blk.{il}.{name}.weight"));
            norms.push([
                norm("ln1")?, norm("attn_q_norm")?, norm("attn_k_norm")?,
                norm("attn_post_norm")?, norm("ln2")?, norm("ffn_post_norm")?,
            ]);
        }
        let ctx = &mut self.weights.ctx;
        let layers = &self.layers;
        let build = || -> std::result::Result<(TensorId, TensorId, TensorId, TensorId), String> {
            let rms = |ctx: &mut Context, x: TensorId, weight: TensorId| {
                let x = ctx.rms_norm_eps(x, c.eps, a)?;
                ctx.binary_like_a(Op::Mul, x, weight, a)
            };
            let patches = ctx.new_named_tensor("gemma4v.patches", TensorType::F32, 2, &[patch_len, n], a)?;
            let columns = ctx.new_named_tensor("gemma4v.columns", TensorType::I32, 1, &[n], a)?;
            let rows = ctx.new_named_tensor("gemma4v.rows", TensorType::I32, 1, &[n], a)?;
            let patch_embd = ctx.reshape(patch_embd, &[patch_len, d])?;
            let mut cur = ctx.mul_mat(patch_embd, patches, a)?;
            let row_bytes = c.n_embd * std::mem::size_of::<f32>();
            for (axis, index) in [columns, rows].into_iter().enumerate() {
                let table = ctx.view_2d(positions, d, c.positions as i64, row_bytes, axis * c.positions * row_bytes)?;
                let table = ctx.get_rows(table, index, a)?;
                cur = ctx.binary_like_a(Op::Add, cur, table, a)?;
            }
            // Half of each head turns with the column, half with the row.
            let rope = |ctx: &mut Context, x: TensorId| {
                let nb = ctx.tensor(x).ok_or("missing rope input")?.nb;
                let mut halves = [x; 2];
                for (axis, index) in [columns, rows].into_iter().enumerate() {
                    let half = ctx.view_3d(x, head / 2, heads, n, nb[1], nb[2], axis * (head / 2) as usize * nb[0])?;
                    halves[axis] = ctx.rope_ext(
                        half, index, None, (head / 2) as i32, GGML_ROPE_TYPE_NEOX, 0,
                        GEMMA4_ROPE_THETA, 1.0, 0.0, 1.0, 32.0, 1.0, a,
                    )?;
                }
                ctx.concat(halves[0], halves[1], 0, a)
            };
            for (il, ([q, k, v, out, gate, up, down], [ln1, q_norm, k_norm, attn_post, ln2, ffn_post])) in
                layers.iter().zip(norms).enumerate()
            {
                let x = rms(ctx, cur, ln1)?;
                let split = |ctx: &mut Context, linear: &Gemma4Linear| {
                    let x = linear.apply(ctx, x)?;
                    ctx.reshape(x, &[head, heads, n])
                };
                let (q, k, v) = (split(ctx, q)?, split(ctx, k)?, split(ctx, v)?);
                let q = rms(ctx, q, q_norm)?;
                let q = rope(ctx, q)?;
                let k = rms(ctx, k, k_norm)?;
                let k = rope(ctx, k)?;
                let v = ctx.rms_norm_eps(v, c.eps, a)?;
                let q = ctx.permute(q, [0, 2, 1, 3])?;
                let mut kv = [k, v];
                for x in &mut kv {
                    let packed = ctx.permute(*x, [0, 2, 1, 3])?;
                    // Metal's maskless attention reads F16 keys and values.
                    *x = if kv_f16 {
                        let half = ctx.new_tensor(TensorType::F16, 3, &[head, n, heads], a)?;
                        ctx.cpy(packed, half, a)?
                    } else {
                        ctx.cont_3d(packed, head, n, heads)?
                    };
                }
                let attn = ctx.flash_attn_ext(q, kv[0], kv[1], None, 1.0, 0.0, 0.0, a)?;
                ctx.flash_attn_ext_set_prec(attn, Prec::F32)?;
                let attn = ctx.reshape(attn, &[d, n])?;
                let attn = out.apply(ctx, attn)?;
                let attn = rms(ctx, attn, attn_post)?;
                cur = ctx.binary_like_a(Op::Add, cur, attn, a)?;

                let x = rms(ctx, cur, ln2)?;
                let gated = gate.apply(ctx, x)?;
                let gated = ctx.unary(gated, UnaryOp::Gelu, a)?;
                let wide = up.apply(ctx, x)?;
                let x = ctx.binary_like_a(Op::Mul, gated, wide, a)?;
                let x = down.apply(ctx, x)?;
                let x = rms(ctx, x, ffn_post)?;
                cur = ctx.binary_like_a(Op::Add, cur, x, a)?;
                ctx.set_tensor_name(cur, format!("gemma4v.blk{il}.out"))?;
            }
            let blocks = ctx.reshape(cur, &[d, pool, n / pool])?;
            let blocks = ctx.permute(blocks, [1, 0, 2, 3])?;
            let blocks = ctx.cont_3d(blocks, pool, d, n / pool)?;
            let sums = ctx.sum_rows(blocks, a)?;
            let sums = ctx.reshape(sums, &[d, n / pool])?;
            cur = ctx.scale(sums, (d as f32).sqrt() / pool as f32, a)?;
            if let Some((bias, scale)) = standardize {
                cur = ctx.binary_like_a(Op::Sub, cur, bias, a)?;
                cur = ctx.binary_like_a(Op::Mul, cur, scale, a)?;
            }
            cur = ctx.rms_norm_eps(cur, c.eps, a)?;
            cur = ctx.mul_mat(projection, cur, a)?;
            ctx.set_tensor_name(cur, "gemma4v.output")?;
            Ok((patches, columns, rows, cur))
        };
        let (patches, columns, rows, output) = build().map_err(LlamaError::format)?;
        let mut graph = Graph::new();
        graph.build_forward_expand(&self.weights.ctx, output).map_err(LlamaError::format)?;
        let session =
            VisionSession::new(&self.runtime, &self.weights.ctx, &graph, output, VisionExecutionConfig::default())?;
        Ok(Gemma4Graph { session, patches, columns, rows, output })
    }
}

fn self_tensor(weights: &LoadedGgufWeights, name: &str) -> Result<TensorId> {
    weights.require_tensor_id(name)
}

fn weight_row_bytes(ctx: &Context, id: TensorId) -> Result<usize> {
    let t = ctx
        .tensor(id)
        .ok_or_else(|| LlamaError::format("missing qkv weight tensor"))?;
    Ok(t.nb[1])
}

fn new_f16_like(ctx: &mut Context, _src: TensorId, ne: &[i64]) -> Result<TensorId> {
    ctx.new_tensor(TensorType::F16, ne.len(), ne, BufferUsage::Activations)
        .map_err(LlamaError::format)
}

fn f32s_as_bytes(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

fn i32s_as_bytes(values: &[i32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

fn bytes_to_f32s(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn required_string(gguf: &GgufFile, key: &str) -> Result<String> {
    match gguf.get_value(key) {
        Some(GgufValue::String(s)) => Ok(String::from_utf8_lossy(s.as_bytes()).into_owned()),
        Some(_) => Err(LlamaError::format(format!("key '{key}' is not a string"))),
        None => Err(LlamaError::format(format!("missing key '{key}'"))),
    }
}

fn required_usize(gguf: &GgufFile, key: &str) -> Result<usize> {
    optional_usize(gguf, key)?
        .ok_or_else(|| LlamaError::format(format!("missing key '{key}'")))
}

fn optional_usize(gguf: &GgufFile, key: &str) -> Result<Option<usize>> {
    match gguf.get_value(key) {
        Some(GgufValue::Uint32(v)) => Ok(Some(*v as usize)),
        Some(GgufValue::Int32(v)) => Ok(Some(*v as usize)),
        Some(GgufValue::Uint64(v)) => Ok(Some(*v as usize)),
        Some(_) => Err(LlamaError::format(format!("key '{key}' is not an integer"))),
        None => Ok(None),
    }
}

fn optional_f32(gguf: &GgufFile, key: &str) -> Result<Option<f32>> {
    match gguf.get_value(key) {
        Some(GgufValue::Float32(v)) => Ok(Some(*v)),
        Some(_) => Err(LlamaError::format(format!("key '{key}' is not a float"))),
        None => Ok(None),
    }
}

fn required_f32_3(gguf: &GgufFile, key: &str) -> Result<[f32; 3]> {
    match gguf.get_value(key) {
        Some(GgufValue::Array(GgufArray::Float32(v))) if v.len() >= 3 => Ok([v[0], v[1], v[2]]),
        Some(_) => Err(LlamaError::format(format!(
            "key '{key}' is not a float array of 3"
        ))),
        None => Err(LlamaError::format(format!("missing key '{key}'"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calc_size_matches_reference_examples() {
        // 512x384 already aligned -> unchanged
        assert_eq!(calc_size_preserved_ratio(512, 384, 32, 8192, 4194304), (512, 384));
        // 500x375 rounds to nearest multiple of 32 (both round up here)
        assert_eq!(calc_size_preserved_ratio(500, 375, 32, 8192, 4194304), (512, 384));
        // huge image scales down under max_pixels
        let (w, h) = calc_size_preserved_ratio(3840, 2160, 32, 8192, 4194304);
        assert!(w * h <= 4194304);
        assert_eq!(w % 32, 0);
        assert_eq!(h % 32, 0);
    }

    #[test]
    fn block_order_covers_all_patches_once() {
        let idx = block_order_row_indices(6, 4);
        let mut seen = vec![false; 24];
        for &i in &idx {
            assert!(!seen[i as usize]);
            seen[i as usize] = true;
        }
        assert!(seen.iter().all(|&s| s));
        // first block: (0,0) (0,1) (1,0) (1,1) in row-major patch coords
        assert_eq!(&idx[0..4], &[0, 1, 6, 7]);
    }

    #[test]
    fn rope_positions_follow_block_order() {
        let pos = vision_rope_positions(4, 2);
        let n = 8;
        // token 0..3 = block at (0,0): (y,x) = (0,0) (0,1) (1,0) (1,1)
        assert_eq!(&pos[0..4], &[0, 0, 1, 1]); // y plane
        assert_eq!(&pos[n..n + 4], &[0, 1, 0, 1]); // x plane
        assert_eq!(pos[2 * n], pos[0]);
        assert_eq!(pos[3 * n], pos[n]);
    }

    #[test]
    fn video_3d_mrope_positions_and_temporal_folding() {
        // grid_t = 3, grid_h = 2, grid_w = 2 -> 12 tokens starting at pos0 = 10.
        let full = mrope_positions_3d(10, 0, 12, 3, 2, 2).unwrap();
        // Plane 0 (t): [10,10,10,10, 11,11,11,11, 12,12,12,12]
        assert_eq!(
            &full[0..12],
            &[10, 10, 10, 10, 11, 11, 11, 11, 12, 12, 12, 12]
        );
        // Plane 1 (h): [10,10,11,11] repeated 3 times
        assert_eq!(
            &full[12..24],
            &[10, 10, 11, 11, 10, 10, 11, 11, 10, 10, 11, 11]
        );
        // Plane 2 (w): [10,11,10,11] repeated 3 times
        assert_eq!(
            &full[24..36],
            &[10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11]
        );
        // Plane 3 (unused): all 0
        assert!(full[36..48].iter().all(|&v| v == 0));
        // Next position advances by max(grid_t, grid_h, grid_w) = 3.
        assert_eq!(mrope_next_pos_3d(10, 3, 2, 2), 13);

        // Chunked slice (offset = 5, batch = 4) must match full slice elementwise.
        let chunk = mrope_positions_3d(10, 5, 4, 3, 2, 2).unwrap();
        for plane in 0..4 {
            assert_eq!(
                &chunk[plane * 4..(plane + 1) * 4],
                &full[plane * 12 + 5..plane * 12 + 9]
            );
        }

        // grid_t == 1 matches 2D image M-RoPE identically.
        let img_planes = mrope_positions_3d(7, 0, 6, 1, 2, 3).unwrap();
        assert_eq!(&img_planes[0..6], &[7, 7, 7, 7, 7, 7]);
        assert_eq!(&img_planes[6..12], &[7, 7, 7, 8, 8, 8]);
        assert_eq!(&img_planes[12..18], &[7, 8, 9, 7, 8, 9]);
        assert_eq!(mrope_next_pos_3d(7, 1, 2, 3), 10);

        // Video vision RoPE positions repeat spatial grid cleanly across grid_t = 3.
        let single_vis = vision_rope_positions(4, 2);
        let video_vis = vision_rope_positions_for_video(3, 4, 2);
        assert_eq!(video_vis.len(), 3 * single_vis.len());
        let n_frame = 8;
        let n_tot = 24;
        for t in 0..3 {
            for plane in 0..4 {
                assert_eq!(
                    &video_vis[plane * n_tot + t * n_frame..plane * n_tot + (t + 1) * n_frame],
                    &single_vis[plane * n_frame..(plane + 1) * n_frame]
                );
            }
        }

        // 5 frames fold into grid_t = 3 temporal pairs: (0,1), (2,3), (4,4).
        let cfg = VisionConfig {
            image_size: 32,
            patch_size: 16,
            n_embd: 64,
            n_ffn: 128,
            n_layers: 1,
            n_heads: 4,
            proj_dim: 64,
            n_merge: 2,
            eps: 1e-6,
            image_mean: [0.5, 0.5, 0.5],
            image_std: [0.5, 0.5, 0.5],
            min_pixels: 32 * 32,
            max_pixels: 256 * 256,
        };
        let frames: Vec<Vec<u8>> = (0..5u8)
            .map(|i| vec![i.wrapping_mul(40); 32 * 32 * 3])
            .collect();
        let frame_refs: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
        let prepared = preprocess_video_rgb8(&frame_refs, 32, 32, &cfg).unwrap();
        assert_eq!(prepared.grid_t, 3);
        assert_eq!(prepared.tokens_t(), 3);
        assert_eq!(prepared.tokens_h(), 1);
        assert_eq!(prepared.tokens_w(), 1);
        assert_eq!(prepared.n_tokens(), 3);
        assert_eq!(prepared.patches_t0.len(), prepared.patches_t1.len());
        let per_t = prepared.patches_t0.len() / 3;
        // Last odd frame duplicates itself: t0 == t1 for slice 2.
        assert_eq!(
            &prepared.patches_t0[2 * per_t..3 * per_t],
            &prepared.patches_t1[2 * per_t..3 * per_t]
        );
        // Earlier pair (0, 1) differs across t0 and t1.
        assert_ne!(
            &prepared.patches_t0[0..per_t],
            &prepared.patches_t1[0..per_t]
        );
    }

    fn mini_gemma4(e4b: bool) -> Gemma4VisionConfig {
        Gemma4VisionConfig {
            patch_size: 16, n_embd: 128, n_ffn: 96, n_layers: 2, n_heads: 2, proj_dim: 32, eps: 1e-6,
            positions: 64, standardize: !e4b, max_tokens: 280,
        }
    }

    fn gemma4_metadata(c: &Gemma4VisionConfig) -> Vec<crate::gguf::GgufKeyValue> {
        use crate::gguf::{GgufKeyValue, GgufString};
        let string = |s: &str| GgufValue::String(GgufString::new(s.as_bytes().to_vec()));
        let floats = |v: f32| GgufValue::Array(GgufArray::Float32(vec![v; 3]));
        let number = |n: usize| GgufValue::Uint32(n as u32);
        [
            ("general.architecture", string("clip")),
            ("clip.vision.projector_type", string("gemma4v")),
            ("clip.vision.image_mean", floats(0.0)),
            ("clip.vision.image_std", floats(1.0)),
            ("clip.vision.patch_size", number(c.patch_size)),
            ("clip.vision.embedding_length", number(c.n_embd)),
            ("clip.vision.feed_forward_length", number(c.n_ffn)),
            ("clip.vision.block_count", number(c.n_layers)),
            ("clip.vision.attention.head_count", number(c.n_heads)),
            ("clip.vision.projection_dim", number(c.proj_dim)),
            ("clip.vision.attention.layer_norm_epsilon", GgufValue::Float32(c.eps)),
        ]
        .into_iter()
        .map(|(key, value)| GgufKeyValue { key: key.into(), value })
        .collect()
    }

    /// A small mmproj file of either released kind.
    fn write_gemma4(
        c: &Gemma4VisionConfig,
        path: &std::path::Path,
        edit: impl Fn(&mut Vec<makepad_ai_loader::formats::gguf_write::TensorSpec>),
    ) {
        use makepad_ai_loader::formats::gguf_write::{create, write_range, TensorSpec};
        let kv = gemma4_metadata(c);
        let spec = |name: String, shape: &[usize]| TensorSpec {
            name,
            dimensions: shape.iter().map(|&n| n as u64).collect(),
            tensor_type: TensorType::F32,
        };
        let mut specs: Vec<_> = c.tensor_shapes().into_iter().map(|(name, shape)| spec(name, &shape)).collect();
        if !c.standardize {
            for (il, name) in (0..c.n_layers).flat_map(|il| GEMMA4_LINEARS.map(|name| (il, name))) {
                specs.extend(GEMMA4_RANGES.map(|range| spec(format!("v.blk.{il}.{name}.{range}"), &[1])));
            }
            // The file also holds an audio tower, which this one leaves alone.
            specs.push(spec("mm.a.input_projection.weight".into(), &[4, 4]));
        }
        edit(&mut specs);
        let layout = create(path, &kv, &specs).unwrap();
        let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let mut seed = 0x1234_5677u32;
        for (i, spec) in specs.iter().enumerate() {
            let gain = 1.5 / (spec.dimensions[0] as f32).sqrt();
            let bytes: Vec<u8> = (0..spec.dimensions.iter().product::<u64>())
                .flat_map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    let noise = seed as i32 as f32 / 2147483648.0;
                    // Ranges narrow enough that every clamp changes values.
                    let value = match spec.name.as_str() {
                        name if name.ends_with("_min") => -0.9 + 0.1 * noise,
                        name if name.ends_with("_max") => 0.8 + 0.1 * noise,
                        name if name.ends_with("q_norm.weight") || name.ends_with("k_norm.weight") => 0.4 + 0.1 * noise,
                        GEMMA4_STD_BIAS => 0.3 * noise,
                        _ if spec.dimensions.len() == 1 => 0.8 + 0.2 * noise,
                        GEMMA4_PATCH_EMBD => 0.1 * noise,
                        _ => noise * gain,
                    };
                    value.to_le_bytes()
                })
                .collect();
            write_range(&mut file, &layout, i, 0, &bytes).unwrap();
        }
    }

    #[test]
    fn gemma4_file_is_checked_before_it_loads() {
        let c = mini_gemma4(true);
        let read = |edit: &dyn Fn(&mut Vec<makepad_ai_loader::formats::gguf_write::TensorSpec>)| {
            let file = crate::gemma4::tests::temp_path("mmproj");
            write_gemma4(&c, &file.0, edit);
            let gguf = GgufFile::open(&file.0).unwrap();
            Gemma4VisionConfig::from_gguf(&gguf).map_err(|e| e.to_string())
        };
        assert_eq!(read(&|_| {}).unwrap(), c);
        let missing = read(&|s| s.retain(|t| t.name != "v.blk.1.attn_k.weight"));
        assert!(missing.unwrap_err().contains("v.blk.1.attn_k.weight"));
        let turned = read(&|s| s.iter_mut().find(|t| t.name == "v.blk.0.ffn_up.weight").unwrap().dimensions.reverse());
        assert!(turned.unwrap_err().contains("v.blk.0.ffn_up.weight"));
        let unknown = read(&|s| s.iter_mut().find(|t| t.name.ends_with("0.ffn_up.input_min")).unwrap().name = "v.new".into());
        assert!(unknown.unwrap_err().contains("v.new"));
    }

    #[test]
    fn gemma4_hostile_sizes_are_refused_before_they_allocate() {
        use makepad_ai_loader::formats::gguf_write::{create, TensorSpec};
        let read = |edit: &dyn Fn(&mut Gemma4VisionConfig)| {
            let mut c = mini_gemma4(true);
            edit(&mut c);
            let table = TensorSpec {
                name: GEMMA4_POSITION_EMBD.into(), dimensions: vec![128, 64, 2], tensor_type: TensorType::F32,
            };
            let file = crate::gemma4::tests::temp_path("mmproj");
            create(&file.0, &gemma4_metadata(&c), &[table]).unwrap();
            Gemma4VisionConfig::from_gguf(&GgufFile::open(&file.0).unwrap()).unwrap_err().to_string()
        };
        let huge = u32::MAX as usize;
        for size in [0, huge] {
            assert!(read(&|c| c.n_layers = size).contains("block_count"));
            assert!(read(&|c| c.n_embd = size).contains("embedding_length"));
            assert!(read(&|c| c.n_ffn = size).contains("feed_forward_length"));
            assert!(read(&|c| c.n_heads = size).contains("head_count"));
            assert!(read(&|c| c.proj_dim = size).contains("projection_dim"));
            assert!(read(&|c| c.patch_size = size).contains("patch_size"));
        }
        for size in [129, 1024] {
            assert!(read(&|c| c.patch_size = size).contains("patch_size"));
        }
        for eps in [f32::NAN, f32::INFINITY, 0.0, -1.0] {
            assert!(read(&|c| c.eps = eps).contains("epsilon"));
        }
    }

    #[test]
    fn gemma4_picture_memory_is_checked_before_the_resize() {
        let rgb = [0u8; 3 * 4 * 4];
        let prepare = |c: &Gemma4VisionConfig| c.prepare(&rgb, 4, 4).map(|p| p.patches.len()).map_err(|e| e.to_string());
        let c = mini_gemma4(true);
        assert_eq!(prepare(&c).unwrap(), 16 * 16 * 9 * 3 * 16 * 16);
        let wide = Gemma4VisionConfig { patch_size: 128, max_tokens: 1024, positions: 1 << 20, ..c };
        assert!(prepare(&wide).unwrap_err().contains("needs more than"));
        let many = Gemma4VisionConfig { patch_size: 128, max_tokens: 1 << 30, positions: 1 << 20, ..wide };
        assert!(prepare(&many).unwrap_err().contains("needs more than"));
    }

    #[test]
    fn gemma4_filter_weights_of_a_long_picture_count_as_memory() {
        let c = Gemma4VisionConfig { positions: 10240, ..mini_gemma4(true) };
        let (width, height) = (75_000_000, 1);
        // Zeroed pages that nothing reads: the size check comes first.
        let error = c.prepare(&vec![0; 3 * width * height], width, height).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("needs more than"), "{error}");
        // Its pixels alone would pass; the weights across it do not.
        let (tw, th) = (280 * c.token_pixels(), c.token_pixels());
        assert!(tw * (th * 9 + height * 4) * 3 < GEMMA4_MAX_PICTURE_BYTES);
        assert!(filter_table_bytes(width, tw).unwrap() > GEMMA4_MAX_PICTURE_BYTES);
        assert!(c.picture_bytes((4032, 3024), (912, 672)).unwrap() < 64 << 20);
        assert_eq!(filter_table_bytes(usize::MAX, 48), None);
    }

    #[test]
    fn gemma4_grid_keeps_the_aspect_ratio_within_the_token_limit() {
        let mut c = mini_gemma4(true);
        c.positions = 10240;
        assert_eq!(c.token_grid(640, 480).unwrap(), (19, 14));
        assert_eq!(c.token_grid(64, 48).unwrap(), (19, 14), "small pictures are scaled up");
        assert_eq!(c.token_grid(1000, 1).unwrap(), (280, 1));
        assert_eq!(c.token_grid(1, 100).unwrap(), (1, 167));
        c.max_tokens = 70;
        let (w, h) = c.token_grid(1920, 1080).unwrap();
        assert!(w * h <= 70 && w > h);
        assert!(c.token_grid(0, 5).is_err());
        assert!(c.prepare(&[0; 5], 1, 2).is_err());
    }

    #[test]
    fn bicubic_resize_keeps_flat_colour_and_size() {
        let flat: Vec<u8> = [10u8, 200, 255].repeat(35);
        for (w, h) in [(7, 5), (3, 2), (20, 11)] {
            assert_eq!(resize_bicubic_u8(&flat, 7, 5, w, h), [10u8, 200, 255].repeat(w * h));
        }
        let ramp: Vec<u8> = (0..60).map(|i| i as u8 * 4).collect();
        assert_eq!(resize_bicubic_u8(&ramp, 5, 4, 5, 4), ramp);
    }

    /// The tower written out plainly, one scalar at a time.
    #[cfg(target_os = "macos")]
    fn gemma4_reference(gguf: &GgufFile, c: &Gemma4VisionConfig, input: &Gemma4Patches) -> Vec<f32> {
        let tensor = |name: &str| bytes_to_f32s(&gguf.read_tensor_bytes(name).unwrap());
        let d = c.n_embd;
        let mat_mul = |w: &[f32], x: &[f32], cols: usize| -> Vec<f32> {
            x.chunks_exact(cols)
                .flat_map(|x| w.chunks_exact(cols).map(move |w| w.iter().zip(x).map(|(a, b)| a * b).sum::<f32>()))
                .collect()
        };
        let linear = |stem: &str, x: &[f32], cols: usize| -> Vec<f32> {
            let bound = |range: &str| {
                let name = format!("{stem}.{range}");
                gguf.get_tensor(&name).map(|_| tensor(&name)[0])
            };
            let limit = |x: &[f32], min: Option<f32>, max: Option<f32>| -> Vec<f32> {
                x.iter().map(|v| v.max(min.unwrap_or(f32::MIN)).min(max.unwrap_or(f32::MAX))).collect()
            };
            let x = limit(x, bound("input_min"), bound("input_max"));
            limit(&mat_mul(&tensor(&format!("{stem}.weight")), &x, cols), bound("output_min"), bound("output_max"))
        };
        let rms = |x: &[f32], width: usize, weight: Option<&[f32]>| -> Vec<f32> {
            x.chunks_exact(width)
                .flat_map(|row| {
                    let scale = (row.iter().map(|v| v * v).sum::<f32>() / width as f32 + c.eps).sqrt().recip();
                    (0..width).map(move |i| row[i] * scale * weight.map_or(1.0, |w| w[i]))
                })
                .collect()
        };
        let add = |a: &mut [f32], b: &[f32]| a.iter_mut().zip(b).for_each(|(a, b)| *a += b);
        let n = input.rows.len();
        let mut cur = mat_mul(&tensor(GEMMA4_PATCH_EMBD), &input.patches, 3 * c.patch_size * c.patch_size);
        let table = tensor(GEMMA4_POSITION_EMBD);
        for (i, row) in cur.chunks_exact_mut(d).enumerate() {
            add(row, &table[input.columns[i] as usize * d..][..d]);
            add(row, &table[(c.positions + input.rows[i] as usize) * d..][..d]);
        }
        let head = c.head_dim();
        let rope = |x: &mut [f32]| {
            for (i, x) in x.chunks_exact_mut(head).enumerate() {
                let at = [input.columns[i / c.n_heads], input.rows[i / c.n_heads]];
                for (half, at) in x.chunks_exact_mut(head / 2).zip(at) {
                    let pairs = head / 4;
                    for j in 0..pairs {
                        let (sin, cos) = (at as f32 * GEMMA4_ROPE_THETA.powf(-(j as f32) / pairs as f32)).sin_cos();
                        let (a, b) = (half[j], half[j + pairs]);
                        half[j] = a * cos - b * sin;
                        half[j + pairs] = b * cos + a * sin;
                    }
                }
            }
        };
        for il in 0..c.n_layers {
            let name = |suffix: &str| format!("v.blk.{il}.{suffix}");
            let norm = |suffix: &str| tensor(&name(&format!("{suffix}.weight")));
            let x = rms(&cur, d, Some(&norm("ln1")));
            let mut q = rms(&linear(&name("attn_q"), &x, d), head, Some(&norm("attn_q_norm")));
            let mut k = rms(&linear(&name("attn_k"), &x, d), head, Some(&norm("attn_k_norm")));
            let v = rms(&linear(&name("attn_v"), &x, d), head, None);
            rope(&mut q);
            rope(&mut k);
            let mut out = vec![0f32; n * d];
            for (i, (q, out)) in q.chunks_exact(head).zip(out.chunks_exact_mut(head)).enumerate() {
                let slot = |j: usize| (j * c.n_heads + i % c.n_heads) * head;
                let scores: Vec<f32> =
                    (0..n).map(|j| q.iter().zip(&k[slot(j)..]).map(|(a, b)| a * b).sum::<f32>()).collect();
                let top = scores.iter().copied().fold(f32::MIN, f32::max);
                let sum: f32 = scores.iter().map(|s| (s - top).exp()).sum();
                for (j, score) in scores.iter().enumerate() {
                    let weight = (score - top).exp() / sum;
                    out.iter_mut().zip(&v[slot(j)..]).for_each(|(o, v)| *o += weight * v);
                }
            }
            add(&mut cur, &rms(&linear(&name("attn_out"), &out, d), d, Some(&norm("attn_post_norm"))));
            let x = rms(&cur, d, Some(&norm("ln2")));
            let gate = linear(&name("ffn_gate"), &x, d);
            let mut wide = linear(&name("ffn_up"), &x, d);
            for (w, g) in wide.iter_mut().zip(gate) {
                *w *= 0.5 * g * (1.0 + (std::f32::consts::FRAC_2_PI.sqrt() * (g + 0.044715 * g * g * g)).tanh());
            }
            add(&mut cur, &rms(&linear(&name("ffn_down"), &wide, c.n_ffn), d, Some(&norm("ffn_post_norm"))));
        }
        let mut pooled = Vec::new();
        for block in cur.chunks_exact(9 * d) {
            pooled.extend((0..d).map(|i| (0..9).map(|p| block[p * d + i]).sum::<f32>() / 9.0 * (d as f32).sqrt()));
        }
        if c.standardize {
            let (bias, scale) = (tensor(GEMMA4_STD_BIAS), tensor(GEMMA4_STD_SCALE));
            for row in pooled.chunks_exact_mut(d) {
                (0..d).for_each(|i| row[i] = (row[i] - bias[i]) * scale[i]);
            }
        }
        mat_mul(&tensor(GEMMA4_PROJECTION), &rms(&pooled, d, None), d)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn gemma4_tower_matches_the_reference() {
        for e4b in [true, false] {
            let file = crate::gemma4::tests::temp_path("mmproj");
            write_gemma4(&mini_gemma4(e4b), &file.0, |_| {});
            let mut tower = Gemma4VisionTower::load(file.0.to_str().unwrap()).unwrap();
            tower.config.max_tokens = 12;
            let rgb: Vec<u8> = (0..90 * 60 * 3).map(|i| (i * 31 % 251) as u8).collect();
            let mut descriptors = Vec::new();
            // The second picture has another grid of the same patch count.
            for (w, h) in [(90, 60), (60, 90), (30, 30), (90, 60)] {
                let rgb = &rgb[..w * h * 3];
                let got = tower.encode_rgb8(rgb, w, h).unwrap();
                let input = tower.config.prepare(rgb, w, h).unwrap();
                assert_eq!(got.embeddings.len(), got.tokens_w * got.tokens_h * tower.config.proj_dim);
                let want = gemma4_reference(&GgufFile::open(&file.0).unwrap(), &tower.config, &input);
                let worst = got.embeddings.iter().zip(&want).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
                let range = want.iter().fold(0.0f32, |m, x| m.max(x.abs()));
                assert!(worst <= 0.005 * range, "e4b {e4b}, {w}x{h}: off by {worst} in a range of {range}");
                descriptors.push(tower.weights.ctx.tensors().len());
            }
            assert_eq!(descriptors, [descriptors[0]; 4], "an old graph's descriptors stayed");
        }
    }
}
