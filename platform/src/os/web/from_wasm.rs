use crate::{
    cursor::MouseCursor, draw_shader::{CxDrawShaderMapping, CxDrawShaderOptions, DrawShaderAttrFormat, DrawShaderBlendOp, DrawShaderColorFormat, DrawShaderGlslTextureBinding}, draw_vars::DRAW_CALL_TEXTURE_SLOTS,
    makepad_math::Vec4f, makepad_script::shader::{SamplerAddress, SamplerFilter, ShaderSampler, TextureType}, makepad_wasm_bridge::*,
    makepad_script::shader_ir_wgsl::{WgslBindingTable, WgslTextureDim, WgslUniformKind},
};

// WebBrowser API

#[derive(FromWasm)]
pub struct FromWasmA11yUpdate {
    pub window: u32,
    pub bytes: WasmDataU8,
}

#[derive(FromWasm)]
pub struct FromWasmA11yActionDone {
    pub req_lo: u32,
    pub req_hi: u32,
    pub result: u32,
}

/// Bytes for the page that hosts this app, on `channel` (`CxOsOp::SendWebHostBytes`): the
/// browser host posts them to its `hostBridge`.
#[derive(FromWasm)]
pub struct FromWasmHostBytes {
    pub channel: u32,
    pub bytes: WasmDataU8,
}

#[derive(FromWasm)]
pub struct FromWasmStartTimer {
    pub repeats: bool,
    pub timer_id: f64,
    pub interval: f64,
}

#[derive(FromWasm)]
pub struct FromWasmStopTimer {
    pub timer_id: f64,
}

#[derive(FromWasm)]
pub struct FromWasmStartLocationUpdates {}

#[derive(FromWasm)]
pub struct FromWasmStopLocationUpdates {}

#[derive(FromWasm)]
pub struct FromWasmFullScreen {}

#[derive(FromWasm)]
pub struct FromWasmNormalScreen {}

/// Requests or releases the canvas pointer lock; the browser answers with `ToWasmPointerLockChanged`.
#[derive(FromWasm)]
pub struct FromWasmLockMousePointer {
    pub lock: bool,
}

#[derive(FromWasm)]
pub struct FromWasmRequestAnimationFrame {}

/// Asks for an animation frame once `performance.now()` reaches `at`, in seconds.
#[derive(FromWasm)]
pub struct FromWasmRequestAnimationFrameAt {
    pub at: f64,
}

#[derive(FromWasm)]
pub struct FromWasmSetDocumentTitle {
    pub title: String,
}

#[derive(FromWasm)]
pub struct FromWasmSetMouseCursor {
    pub web_cursor: u32,
}

impl FromWasmSetMouseCursor {
    pub fn new(cursor: MouseCursor) -> Self {
        Self {
            web_cursor: match cursor {
                MouseCursor::Hidden => 0,
                MouseCursor::Default => 1,
                MouseCursor::Crosshair => 2,
                MouseCursor::Hand => 3,
                MouseCursor::Arrow => 4,
                MouseCursor::Move => 5,
                MouseCursor::Text => 6,
                MouseCursor::Wait => 7,
                MouseCursor::Help => 8,
                MouseCursor::NotAllowed => 9,
                MouseCursor::NResize => 10,
                MouseCursor::NeResize => 11,
                MouseCursor::EResize => 12,
                MouseCursor::SeResize => 13,
                MouseCursor::SResize => 14,
                MouseCursor::SwResize => 15,
                MouseCursor::WResize => 16,
                MouseCursor::NwResize => 17,

                MouseCursor::NsResize => 18,
                MouseCursor::NeswResize => 19,
                MouseCursor::EwResize => 20,
                MouseCursor::NwseResize => 21,
                MouseCursor::ColResize => 22,
                MouseCursor::RowResize => 23,
                MouseCursor::Grab => 24,
                MouseCursor::Grabbing => 25,
            },
        }
    }
}

#[derive(FromWasm)]
pub struct FromWasmTextCopyResponse {
    pub response: String,
    pub html: String,
    pub markdown: String,
}

#[derive(FromWasm)]
pub struct FromWasmCopyToClipboard {
    pub text: String,
    pub html: String,
}

/// A clipboard read asked outside a paste event (`Cx::read_clipboard`): the page reads the
/// clipboard and answers with `ToWasmPasteFlavours`, empty where it may not.
#[derive(FromWasm)]
pub struct FromWasmReadClipboard {}

/// Measure each frame's GPU time where the browser offers a timer query
/// (EXT_disjoint_timer_query_webgl2), for window timing and profiling.
#[derive(FromWasm)]
pub struct FromWasmGpuFrameTimer {
    pub on: bool,
}

/// The GPU inventory (`Cx::gpu_inventory`) as JSON, answering
/// `ToWasmGpuInventory`.
#[derive(FromWasm)]
pub struct FromWasmGpuInventory {
    pub request_id: u32,
    pub json: String,
}

/// A runtime-generated module to instantiate against this module's memory
/// and link into its function table (see `wasm_link`).
#[derive(FromWasm)]
pub struct FromWasmLinkModule {
    pub request_id: u32,
    pub bytes: WasmDataU8,
}

/// Table slots of linked modules to empty.
#[derive(FromWasm)]
pub struct FromWasmUnlinkSlots {
    pub slots: Vec<u32>,
}

#[derive(FromWasm)]
pub struct FromWasmStorageGet {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub namespace: String,
    pub key: String,
}

#[derive(FromWasm)]
pub struct FromWasmStorageSet {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub namespace: String,
    pub key: String,
    pub value: WasmDataU8,
}

#[derive(FromWasm)]
pub struct FromWasmStorageDelete {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub namespace: String,
    pub key: String,
}

#[derive(FromWasm)]
pub struct FromWasmStorageList {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub namespace: String,
    pub prefix: String,
    pub after: String,
    pub has_after: bool,
    pub limit: u32,
}

#[derive(FromWasm)]
pub struct FromWasmStorageGetRange {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub namespace: String,
    pub key: String,
    pub offset_lo: u32,
    pub offset_hi: u32,
    pub len: u32,
}

#[derive(FromWasm)]
pub struct FromWasmStorageStat {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub namespace: String,
    pub key: String,
}

#[derive(FromWasm)]
pub struct FromWasmStorageEstimate {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub namespace: String,
}

#[derive(FromWasm)]
pub struct FromWasmOpenUrl {
    pub url: String,
    pub in_place: bool,
}

#[derive(FromWasm)]
pub struct FromWasmBrowserUpdateUrl {
    pub url: String,
    pub replace: bool,
}

#[derive(FromWasm)]
pub struct FromWasmBrowserHistoryGo {
    pub delta: f64,
}

#[derive(FromWasm)]
pub struct FromWasmShowTextIME {
    pub x: f64,
    pub y: f64,
}

#[derive(FromWasm)]
pub struct FromWasmHideTextIME {}

#[derive(FromWasm)]
pub struct FromWasmKeyFocusTakesText {
    pub takes_text: bool,
}

#[derive(FromWasm)]
pub struct FromWasmSetVirtualFileLimits {
    pub max_file_size: f64,
    pub max_total_size: f64,
}

#[derive(FromWasm)]
pub struct FromWasmSelectFileDialog {
    pub id_lo: u32,
    pub id_hi: u32,
    pub accept: String,
    pub multiple: bool,
    pub max_file_size: f64,
    pub max_total_size: f64,
}
/*
#[derive(FromWasm)]
pub struct FromWasmWebSocketOpen {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub url: String,
    pub method: String,
    pub headers: String,
    pub body: WasmDataU8,
}

#[derive(FromWasm)]
pub struct FromWasmWebSocketSendBinary{
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub data: WasmDataU8
}

#[derive(FromWasm)]
pub struct FromWasmWebSocketSendString{
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub data: String
}
*/
#[derive(Clone, PartialEq, Eq, FromWasm)]
pub struct WTextureInput {
    pub ty: String,
    pub name: String,
    pub slot: u32,
    pub stages: u32,
    pub filter: u32,
    pub address: u32,
    pub compare: bool,
    pub anisotropy: u32,
}

impl WTextureInput {
    pub fn from_binding(mapping: &CxDrawShaderMapping, b: &DrawShaderGlslTextureBinding) -> Result<Self, &'static str> {
        let texture = mapping.textures.get(b.texture_slot as usize).ok_or("invalid WebGL texture slot")?;
        let sampler = mapping.samplers.get(b.sampler_index as usize).ok_or("invalid WebGL sampler index")?;
        let ty = match texture.tex_type {
            TextureType::Texture1d | TextureType::Texture2d | TextureType::TextureVideo => "sampler2D",
            TextureType::TextureDepth => "sampler2DShadow",
            TextureType::TextureCube => "samplerCube",
            TextureType::TextureCubeArray => return Err("WebGL2 does not support cube array textures"),
            TextureType::Texture1dArray | TextureType::Texture2dArray | TextureType::TextureDepthArray => "sampler2DArray",
            TextureType::Texture3d | TextureType::Texture3dArray => "sampler3D",
        };
        Ok(Self {
            ty: ty.to_owned(),
            name: b.uniform_name.clone(),
            slot: b.texture_slot,
            stages: u32::from(b.stages),
            filter: u32::from(sampler.filter == SamplerFilter::Linear),
            address: sampler_address_code(sampler.address),
            compare: texture.tex_type == TextureType::TextureDepth,
            anisotropy: u32::from(sampler.anisotropy),
        })
    }
}

#[derive(FromWasm)]
pub struct FromWasmHTTPRequest {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub metadata_id_lo: u32,
    pub metadata_id_hi: u32,
    pub url: String,
    pub method: String,
    pub headers: String,
    pub body: WasmDataU8,
}

#[derive(FromWasm)]
pub struct FromWasmCancelHTTPRequest {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
}

#[derive(FromWasm)]
pub struct FromWasmCheckPermission {
    pub permission: String,
    pub request_id: u32,
}

#[derive(FromWasm)]
pub struct FromWasmRequestPermission {
    pub permission: String,
    pub request_id: u32,
}

// WebGL API

#[derive(FromWasm)]
#[cfg_attr(test, derive(ToWasm, Debug, PartialEq))]
pub struct WVertexAttrib {
    pub name: String,
    pub offset: u32,
    pub size: u32,
    pub stride: u32,
    pub gl_type: u32,
    pub normalized: u32,
    pub integer: u32,
}

/// Each program's first draw in a frame of its own (`Cx::spread_first_draws`).
#[derive(FromWasm)]
pub struct FromWasmSpreadFirstDraws {
    pub on: bool,
}

#[derive(FromWasm)]
pub struct FromWasmCompileWebGLShader {
    pub shader_id: usize,
    pub shader_name: String,
    /// Same format codes as WColorTarget, for capability checks at compilation.
    pub color_format: u32,
    pub blend_add: bool,
    pub outputs: u32,
    pub vertex: String,
    pub pixel: String,
    pub geometry_slots: usize,
    pub instance_slots: usize,
    pub textures: Vec<WTextureInput>,
    pub geom_attribs: Vec<WVertexAttrib>,
    pub inst_attribs: Vec<WVertexAttrib>,
}

/// The colour-target code both shader messages carry (the codes of `WColorTarget::format`, plus
/// 4 R16F, 5 R8 and 6 RG16F).
pub fn web_color_format_code(format: DrawShaderColorFormat) -> u32 {
    match format {
        DrawShaderColorFormat::Rf32 => 1,
        DrawShaderColorFormat::Rgba32F => 2,
        DrawShaderColorFormat::Rgba16F => 3,
        DrawShaderColorFormat::Rf16 => 4,
        DrawShaderColorFormat::Ru8 => 5,
        DrawShaderColorFormat::Rgf16 => 6,
        DrawShaderColorFormat::Bgra8Unorm | DrawShaderColorFormat::Bgra8NoBlend => 0,
    }
}

/// A WGSL draw shader for the page's WebGPU driver: the module and every binding its pipeline
/// layout needs (`makepad_script::shader_ir_wgsl::WgslDrawShaderSource`).
#[derive(FromWasm)]
#[cfg_attr(test, derive(ToWasm, Debug, PartialEq))]
pub struct FromWasmCompileWebGpuShader {
    pub shader_id: usize,
    pub name: String,
    pub wgsl: String,
    /// The module enables `f16` (the device needs `shader-f16`).
    pub uses_f16: bool,
    /// `web_color_format_code`.
    pub color_format: u32,
    /// 0 over (premultiplied source-over), 1 max, 2 add (`DrawShaderBlendOp`).
    pub blend_op: u32,
    pub outputs: u32,
    /// The state of its draws (`web_draw_state_bits`), for the pipelines made before one.
    pub draw_state: u32,
    /// No draw needs it yet: built in the background, and unanswered until
    /// `FromWasmUseWebGpuShader`.
    pub prewarm: bool,
    pub geometry_slots: usize,
    pub instance_slots: usize,
    /// The vertex buffer's `packed_geometry_<i>` inputs (`wgsl_geometry_attribs`).
    pub geom_attribs: Vec<WVertexAttrib>,
    pub bindings: WWgslBindingTable,
}

/// The first draw of a shader sent with `prewarm` comes: the page answers for it once
/// (`ToWasmWebGLShadersDone`) as for any other compile, at once when it is built.
#[derive(FromWasm)]
pub struct FromWasmUseWebGpuShader {
    pub shader_id: usize,
}

/// A draw's pipeline state as the page's WebGPU driver keys it (web_gpu.js FromWasmDrawCall).
pub fn web_draw_state_bits(options: &CxDrawShaderOptions, color_format: DrawShaderColorFormat, blend_op: DrawShaderBlendOp) -> u32 {
    let add = blend_op == DrawShaderBlendOp::Add;
    options.depth_write as u32 | (options.depth_test_greater as u32) << 1
        | ((options.alpha_blend && (color_format.blends() || add)) as u32) << 2
        | ((blend_op == DrawShaderBlendOp::Max) as u32) << 3 | (add as u32) << 4 | (options.cull_mode as u32) << 5
}

/// `WgslBindingTable`: each list in binding order.
#[derive(FromWasm)]
#[cfg_attr(test, derive(ToWasm, Debug, PartialEq))]
pub struct WWgslBindingTable {
    /// The group of the textures, samplers, own uniform buffers and storage buffers.
    pub resource_group: u32,
    pub uniforms: Vec<WWgslUniformBinding>,
    pub textures: Vec<WWgslTextureBinding>,
    pub samplers: Vec<WWgslSamplerBinding>,
    pub storage_buffers: Vec<WWgslStorageBinding>,
    /// The instance records' read-only storage buffer, at (`instance_group`, `instance_binding`).
    pub has_instance_buffer: bool,
    pub instance_group: u32,
    pub instance_binding: u32,
}

#[derive(FromWasm)]
#[cfg_attr(test, derive(ToWasm, Debug, PartialEq))]
pub struct WWgslUniformBinding {
    pub name: String,
    /// 0 draw_pass, 1 draw_list, 2 draw_call, 3 user (dyn), 4 live (scope), 5 the draw's own
    /// uniform buffer (`WgslUniformKind`).
    pub kind: u32,
    pub group: u32,
    pub binding: u32,
    /// The block's std140 size in bytes (its minimum binding size).
    pub std140_size: u32,
}

#[derive(FromWasm)]
#[cfg_attr(test, derive(ToWasm, Debug, PartialEq))]
pub struct WWgslTextureBinding {
    /// The draw call's texture slot; `u32::MAX` for the XR depth texture.
    pub slot: u32,
    pub group: u32,
    pub binding: u32,
    /// The view dimension: 0 2d, 1 2d-array, 2 3d, 3 cube, 4 cube-array.
    pub dim: u32,
    /// Sample type `depth`.
    pub depth: bool,
    /// Sample type `float`; else `unfilterable-float` (or `depth`).
    pub filterable: bool,
    pub xr_depth: bool,
}

#[derive(FromWasm)]
#[cfg_attr(test, derive(ToWasm, Debug, PartialEq))]
pub struct WWgslSamplerBinding {
    pub group: u32,
    pub binding: u32,
    /// Binding type `filtering`; else `non-filtering` (or `comparison`).
    pub filtering: bool,
    pub compare: bool,
    /// The sampler's index in the shader's samplers; its state follows.
    pub index: u32,
    /// 1 linear, 0 nearest.
    pub filter: u32,
    /// The address codes of `WTextureInput`.
    pub address: u32,
    pub anisotropy: u32,
}

#[derive(FromWasm)]
#[cfg_attr(test, derive(ToWasm, Debug, PartialEq))]
pub struct WWgslStorageBinding {
    pub name: String,
    pub group: u32,
    pub binding: u32,
}

fn sampler_address_code(address: SamplerAddress) -> u32 {
    match address {
        SamplerAddress::Repeat => 0,
        SamplerAddress::ClampToEdge => 1,
        SamplerAddress::ClampToZero => 2,
        SamplerAddress::MirroredRepeat => 3,
    }
}

impl WWgslBindingTable {
    /// The wire form of a WGSL module's bindings: texture slots counted from
    /// `texture_binding_base`, sampler state from the shader's `samplers` (the list
    /// `WgslSamplerBinding::index` indexes).
    pub fn from_table(table: &WgslBindingTable, texture_binding_base: u32, samplers: &[ShaderSampler]) -> Result<Self, &'static str> {
        let (has_instance_buffer, (instance_group, instance_binding)) = match table.instance {
            Some(at) => (true, at),
            None => (false, (0, 0)),
        };
        Ok(Self {
            resource_group: table.resource_group,
            uniforms: table.uniforms.iter().map(|u| WWgslUniformBinding {
                name: u.name.to_string(),
                kind: match u.kind {
                    WgslUniformKind::DrawPass => 0,
                    WgslUniformKind::DrawList => 1,
                    WgslUniformKind::DrawCall => 2,
                    WgslUniformKind::User => 3,
                    WgslUniformKind::Live => 4,
                    WgslUniformKind::Custom => 5,
                },
                group: u.group,
                binding: u.binding,
                std140_size: u.size,
            }).collect(),
            textures: table.textures.iter().map(|t| {
                let slot = match t.xr_depth {
                    true => u32::MAX,
                    false => t.binding.checked_sub(texture_binding_base).ok_or("WGSL texture binding before the first texture slot")?,
                };
                Ok(WWgslTextureBinding {
                    slot,
                    group: table.resource_group,
                    binding: t.binding,
                    dim: match t.dim {
                        WgslTextureDim::D2 => 0,
                        WgslTextureDim::D2Array => 1,
                        WgslTextureDim::D3 => 2,
                        WgslTextureDim::Cube => 3,
                        WgslTextureDim::CubeArray => 4,
                    },
                    depth: t.depth,
                    filterable: t.filterable,
                    xr_depth: t.xr_depth,
                })
            }).collect::<Result<_, &'static str>>()?,
            samplers: table.samplers.iter().map(|s| {
                let state = samplers.get(s.index as usize).ok_or("WGSL sampler index outside the shader's samplers")?;
                Ok(WWgslSamplerBinding {
                    group: table.resource_group,
                    binding: s.binding,
                    filtering: s.filtering,
                    compare: s.compare,
                    index: s.index,
                    filter: u32::from(state.filter == SamplerFilter::Linear),
                    address: sampler_address_code(state.address),
                    anisotropy: u32::from(state.anisotropy),
                })
            }).collect::<Result<_, &'static str>>()?,
            storage_buffers: table.storage_buffers.iter().map(|s| WWgslStorageBinding {
                name: s.name.to_string(),
                group: table.resource_group,
                binding: s.binding,
            }).collect(),
            has_instance_buffer,
            instance_group,
            instance_binding,
        })
    }
}

/// The vertex buffer as a WGSL draw module reads it: `packed_geometry_<i>` at `@location(i)`,
/// four u32 words each (the last one fewer), `stride` bytes per vertex.
pub fn wgsl_geometry_attribs(geometry_slots: usize, stride: usize) -> Vec<WVertexAttrib> {
    (0..geometry_slots.div_ceil(4)).map(|i| WVertexAttrib {
        name: format!("packed_geometry_{}", i),
        offset: (i * 16) as u32,
        size: (geometry_slots - i * 4).min(4) as u32,
        stride: stride as u32,
        gl_type: DrawShaderAttrFormat::U32x1.gl_type_code(),
        normalized: 0,
        integer: 1,
    }).collect()
}

#[derive(FromWasm)]
pub struct FromWasmAllocArrayBuffer {
    pub buffer_id: usize,
    pub data: WasmPtrF32,
    pub byte_data: WasmPtrU8,
}

/// The bytes `start..end` of the vertices changed. The data is all of them, for a buffer that
/// does not hold the rest.
#[derive(FromWasm)]
pub struct FromWasmUpdateArrayBuffer {
    pub buffer_id: usize,
    pub start: usize,
    pub end: usize,
    pub data: WasmPtrF32,
    pub byte_data: WasmPtrU8,
}

/// The bytes `start..end` of the u32 indices changed. The data is all of them, as in
/// `FromWasmUpdateArrayBuffer`.
#[derive(FromWasm)]
pub struct FromWasmUpdateIndexBuffer {
    pub buffer_id: usize,
    pub start: usize,
    pub end: usize,
    pub data: WasmPtrU32,
}

#[derive(FromWasm)]
pub struct FromWasmCreateInstanceSlab {
    pub slab_slot: u32,
    pub backing_generation: u32,
    // Power-of-two rounding can take a wasm32 byte count to 4 GiB.
    pub capacity_bytes: f64,
}

#[derive(FromWasm, ToWasm)]
pub struct WInstanceRegion {
    pub index: u32,
    pub gen: u32,
}

#[derive(FromWasm)]
pub struct FromWasmWriteInstanceRegion {
    pub slab_slot: u32,
    pub backing_generation: u32,
    pub region: WInstanceRegion,
    pub byte_off: usize,
    pub byte_len: usize,
    pub parts: Vec<WasmPtrU8>,
}

#[derive(FromWasm)]
pub struct FromWasmFlushInstanceUploads {}

#[derive(FromWasm)]
pub struct WCustomUniformBuffer {
    pub block_name: String,
    pub data: WasmPtrU8,
    pub generation_lo: u32,
    pub generation_hi: u32,
}

#[derive(FromWasm)]
pub struct FromWasmAllocIndexBuffer {
    pub buffer_id: usize,
    pub data: WasmPtrU32,
    pub byte_data: WasmPtrU8,
    pub index_width: u32,
}

#[derive(FromWasm)]
pub struct FromWasmAllocVao {
    pub vao_id: usize,
    pub shader_id: usize,
    pub geom_ib_id: usize,
    pub geom_vb_id: usize,
    pub slab_slot: u32,
    pub backing_generation: u32,
    pub region: WInstanceRegion,
    pub byte_off: usize,
    pub byte_len: usize,
    pub instance_byte_offset: usize,
}

#[derive(FromWasm)]
pub struct WInstanceSlab {
    pub slab_slot: u32,
    pub backing_generation: u32,
}

/// Deletes WebGL objects whose owning Rust pool slots are genuinely free.
/// Each list contains the exact JavaScript table ids; the consumer also
/// invalidates VAOs which depend on a retired vertex/index buffer.
#[derive(FromWasm)]
pub struct FromWasmFreeWebGLResources {
    pub instance_slabs: Vec<WInstanceSlab>,
    pub array_buffer_ids: Vec<usize>,
    pub index_buffer_ids: Vec<usize>,
    pub vao_ids: Vec<usize>,
    pub texture_ids: Vec<usize>,
    pub framebuffer_ids: Vec<usize>,
}

#[derive(FromWasm)]
pub struct FromWasmPollGpuCompletion {
    pub serial_lo: u32,
    pub serial_hi: u32,
}

#[derive(FromWasm, Default)]
pub struct WColor {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Into<WColor> for Vec4f {
    fn into(self) -> WColor {
        WColor {
            r: self.x,
            g: self.y,
            b: self.z,
            a: self.w,
        }
    }
}

/// `mip_levels` levels of the image, level 0 first (each half the size of the one before, at
/// least 1x1); with `generate_mipmaps`, a driver that does not take the levels (or one level)
/// makes the chain from level 0.
#[allow(non_camel_case_types)]
#[derive(FromWasm)]
pub struct FromWasmAllocTextureImage2D_BGRAu8_32 {
    pub texture_id: usize,
    pub width: usize,
    pub height: usize,
    pub generate_mipmaps: bool,
    pub mip_levels: usize,
    pub data: WasmPtrU32,
}

#[allow(non_camel_case_types)]
#[derive(FromWasm)]
pub struct FromWasmUpdateTextureRect_BGRAu8_32 {
    pub texture_id: usize,
    pub image_width: usize,
    pub image_height: usize,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub data: WasmPtrU32,
}

/// The changed rect of an image with one (R32F) or four (RGBA32F) `channels` a texel.
#[allow(non_camel_case_types)]
#[derive(FromWasm)]
pub struct FromWasmUpdateTextureRect_f32 {
    pub texture_id: usize,
    pub image_width: usize,
    pub image_height: usize,
    pub channels: usize,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub data: WasmPtrF32,
}

#[allow(non_camel_case_types)]
#[derive(FromWasm)]
pub struct FromWasmAllocTextureImage2D_Ru8 {
    pub texture_id: usize,
    pub width: usize,
    pub height: usize,
    pub data: WasmPtrU8,
}

#[allow(non_camel_case_types)]
#[derive(FromWasm)]
pub struct FromWasmAllocTextureImage2D_Rf32 {
    pub texture_id: usize,
    pub width: usize,
    pub height: usize,
    pub data: WasmPtrF32,
}

#[allow(non_camel_case_types)]
#[derive(FromWasm)]
pub struct FromWasmAllocTextureImage2D_RGBAf32 {
    pub texture_id: usize,
    pub width: usize,
    pub height: usize,
    pub data: WasmPtrF32,
}

#[allow(non_camel_case_types)]
#[derive(FromWasm)]
pub struct FromWasmAllocTextureCube_BGRAu8_32 {
    pub texture_id: usize,
    pub width: usize,
    pub height: usize,
    pub data: WasmPtrU32,
}

/// A 2D array of equal-length mip chains (`mip_levels` levels each), layer-major, level 0 first.
#[allow(non_camel_case_types)]
#[derive(FromWasm)]
pub struct FromWasmAllocTextureArray_BGRAu8_32 {
    pub texture_id: usize,
    pub width: usize,
    pub height: usize,
    pub layers: usize,
    pub generate_mipmaps: bool,
    pub mip_levels: usize,
    pub data: WasmPtrU32,
}

/// The `mip_levels` of a level-0-first chain its data (`len` long) holds, each level
/// `level_len(width, height)` long and half the size of the one before: at least 1, at most
/// `max_level + 1` (the levels a native upload takes, frame_build.rs).
pub fn web_mip_levels(width: usize, height: usize, max_level: Option<usize>, len: usize, level_len: fn(usize, usize) -> usize) -> usize {
    let max_level = max_level.unwrap_or(0);
    let (mut w, mut h, mut offset) = (width.max(1), height.max(1), 0usize);
    for level in 0..=max_level {
        offset += level_len(w, h);
        if offset > len {
            return level.max(1);
        }
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
    max_level + 1
}

/// `CompressedTextureFormat` on the wire: 0 BC7, 1 BC5, 2 ASTC 4x4 (each 16-byte 4x4 blocks).
pub fn web_compressed_format_code(format: crate::texture::CompressedTextureFormat) -> u32 {
    use crate::texture::CompressedTextureFormat;
    match format {
        CompressedTextureFormat::Bc7 => 0,
        CompressedTextureFormat::Bc5 => 1,
        CompressedTextureFormat::Astc4x4 => 2,
    }
}

/// A block-compressed mip chain (`mip_levels` levels, level 0 first, each level's blocks in
/// raster order) uploaded as is; only for a driver that reports the format.
#[derive(FromWasm)]
pub struct FromWasmAllocTextureCompressed2D {
    pub texture_id: usize,
    pub width: usize,
    pub height: usize,
    pub format: u32,
    pub mip_levels: usize,
    pub data: WasmPtrU8,
}

/// The 2D array of [`FromWasmAllocTextureCompressed2D`]: equal-length chains, layer-major.
#[derive(FromWasm)]
pub struct FromWasmAllocTextureCompressedArray {
    pub texture_id: usize,
    pub width: usize,
    pub height: usize,
    pub layers: usize,
    pub format: u32,
    pub mip_levels: usize,
    pub data: WasmPtrU8,
}

/// A region of a volume (3D) texture: `data` is the whole `width` x `height` x `depth` image
/// (rows, then slices; format 0 R8, 1 RGBA8), the region at `x`, `y`, `z` goes up. Only sent
/// to a driver that reports volumes (`WGpuInfo::max_texture_3d_size`).
#[derive(FromWasm)]
pub struct FromWasmAllocTextureVolume {
    pub texture_id: usize,
    pub width: usize,
    pub height: usize,
    pub depth: usize,
    pub format: u32,
    pub x: usize,
    pub y: usize,
    pub z: usize,
    pub region_width: usize,
    pub region_height: usize,
    pub region_depth: usize,
    pub data: WasmPtrU8,
}

#[derive(FromWasm, Default)]
pub struct WColorTarget {
    pub texture_id: usize,
    pub init_only: bool,
    pub clear_color: WColor,
    /// Attachment format: 0 RGBA8, 1 R32F, 2 RGBA32F, 3 RGBA16F.
    /// Float color attachments require EXT_color_buffer_float.
    pub format: u32,
}

#[derive(FromWasm, Default)]
pub struct WDepthTarget {
    /// false = the pass has no depth texture (`Default`); a texture id of 0 is
    /// a real texture, so absence needs its own flag.
    pub attached: bool,
    pub texture_id: usize,
    pub init_only: bool,
    pub clear_depth: f32,
}

#[derive(FromWasm)]
pub struct FromWasmBeginRenderTexture {
    pub pass_id: usize,
    pub width: usize,
    pub height: usize,
    /// One per color attachment (several: MRT, written through drawBuffers).
    pub color_targets: Vec<WColorTarget>,
    pub depth_target: WDepthTarget,
    /// Nothing reads the color targets after the pass (`DrawPass::set_color_scratch`).
    pub color_scratch: bool,
}

/// Starts an asynchronous WebGL2 readback of a render-target texture.
/// JavaScript uses a pixel-pack buffer plus a fence and reports the bytes
/// through `ToWasmRenderTextureCapture` on a later animation frame.
#[derive(FromWasm)]
pub struct FromWasmRequestRenderTextureCapture {
    pub texture_id: usize,
    pub register_only: bool,
    pub ticket_lo: u32,
    pub ticket_hi: u32,
    pub width: usize,
    pub height: usize,
}

#[derive(FromWasm)]
pub struct FromWasmBeginRenderCanvas {
    pub clear_color: WColor,
    pub clear_depth: f32,
}

#[derive(FromWasm)]
pub struct FromWasmSetDefaultDepthAndBlendMode {}

#[derive(FromWasm)]
pub struct WInstanceRange {
    pub first: u32,
    pub count: u32,
}

impl From<[u32; 2]> for WInstanceRange {
    fn from([first, count]: [u32; 2]) -> Self {
        Self { first, count }
    }
}

#[derive(FromWasm, Clone, Copy, Debug, Default)]
pub struct WUniformRange {
    pub off: u32,
    pub len: u32,
}

impl From<crate::uniform_stream::UniformRange> for WUniformRange {
    fn from(range: crate::uniform_stream::UniformRange) -> Self {
        Self { off: range.off, len: range.len }
    }
}

#[derive(FromWasm)]
pub struct FromWasmUploadUniformStream {
    pub data: WasmPtrU8,
}

#[derive(FromWasm)]
pub struct FromWasmDrawCall {
    pub scissor: Option<[f32; 4]>,
    pub custom_uniforms: Vec<WCustomUniformBuffer>,
    pub instance_ranges: Vec<WInstanceRange>,
    pub vao_id: usize,
    pub shader_id: usize,
    pub index_width: u32,
    pub depth_write: bool,
    pub depth_test_greater: bool,
    pub alpha_blend: bool,
    /// The shader's `blend_op: @Max`: blend by per-channel max.
    pub blend_max: bool,
    /// The shader's `blend_op: @Add`: ONE/ONE/ADD, alpha included.
    pub blend_add: bool,
    /// 0 = None, 1 = Back, 2 = Front (matches `CullMode as u32`).
    pub cull_mode: u32,
    pub pass_uniforms: WUniformRange,
    pub draw_list_uniforms: WUniformRange,
    pub draw_call_uniforms: WUniformRange,
    pub user_uniforms: WUniformRange,
    pub live_uniforms: WUniformRange,
    pub textures: [Option<usize>; DRAW_CALL_TEXTURE_SLOTS],
}

#[derive(FromWasm)]
pub struct FromWasmXrStartPresenting {}

#[derive(FromWasm)]
pub struct FromWasmXrStopPresenting {}

// WebAudio API
#[derive(FromWasm)]
pub struct FromWasmQueryMidiPorts {}

#[derive(FromWasm)]
pub struct FromWasmUseMidiInputs {
    pub input_uids: Vec<String>,
}

#[derive(FromWasm)]
pub struct FromWasmSendMidiOutput {
    pub uid: String,
    pub data: u32,
}

#[derive(FromWasm)]
pub struct FromWasmQueryAudioDevices {}

#[derive(FromWasm)]
pub struct FromWasmStartAudioOutput {
    pub web_device_id: String,
    pub context_ptr: u32,
}

#[derive(FromWasm)]
pub struct FromWasmStopAudioOutput {}

/// A page opened with `?test=1`: an app's media clock for a test harness
/// (`Cx::web_test_clock`). `film`: the time the picture shows; `rendered`:
/// the media time at the end of the audio rendered so far; `speed`: media
/// seconds per second there.
#[derive(FromWasm)]
pub struct FromWasmTestClock {
    pub film: f64,
    pub rendered: f64,
    pub speed: f64,
}

// Video Playback API

#[derive(FromWasm)]
pub struct FromWasmPrepareVideoPlayback {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
    pub texture_id: usize,
    pub source_url: String,
    pub autoplay: bool,
    pub should_loop: bool,
}

/// A video (or audio clip) in memory (`VideoSource::InMemory`): the page plays it from a
/// `blob:` URL of these bytes, revoked when the player is cleaned up. `mime` may be empty
/// (the browser sniffs the container).
#[derive(FromWasm)]
pub struct FromWasmPrepareVideoBytes {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
    pub texture_id: u32,
    pub mime: String,
    pub bytes: WasmDataU8,
    pub autoplay: bool,
    pub should_loop: bool,
}

#[derive(FromWasm)]
pub struct FromWasmBeginVideoPlayback {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

#[derive(FromWasm)]
pub struct FromWasmPauseVideoPlayback {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

#[derive(FromWasm)]
pub struct FromWasmResumeVideoPlayback {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

#[derive(FromWasm)]
pub struct FromWasmMuteVideoPlayback {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

#[derive(FromWasm)]
pub struct FromWasmUnmuteVideoPlayback {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

#[derive(FromWasm)]
pub struct FromWasmSeekVideoPlayback {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
    pub position_ms_lo: u32,
    pub position_ms_hi: u32,
}

#[derive(FromWasm)]
pub struct FromWasmCleanupVideoPlaybackResources {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

// External video frames

/// A picture the page that hosts this app decoded and holds for `slot` (a `VideoFrame` or an
/// `ImageBitmap`, handed to the WebGL host with `set_external_video_frame`) goes into the
/// texture, without its pixels passing through the wasm memory. The host closes the picture
/// and acknowledges it to the page whether the upload worked or not. Nothing is held: nothing
/// happens.
#[derive(FromWasm)]
pub struct FromWasmBindExternalVideoFrame {
    pub slot: u32,
    pub texture_id: usize,
}

/// The picture held for `slot`, if any, is closed and acknowledged without being shown.
#[derive(FromWasm)]
pub struct FromWasmReleaseExternalVideoSlot {
    pub slot: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw_shader::CullMode;
    use crate::makepad_script::shader::SamplerCoord;
    use crate::makepad_script::shader_ir_wgsl::{WgslSamplerBinding, WgslStorageBinding, WgslTextureBinding, WgslUniformBinding};

    fn named(name: &str) -> LiveId {
        LiveId::from_str_with_lut(name).unwrap()
    }

    fn sampler(filter: SamplerFilter, address: SamplerAddress, compare: bool, anisotropy: u8) -> ShaderSampler {
        ShaderSampler { filter, address, coord: SamplerCoord::Normalized, is_video: false, compare, anisotropy }
    }

    /// A three-group table: the standard blocks in group 0, instances in group 1, the rest in 2.
    fn table() -> WgslBindingTable {
        let uniform = |name, kind, group, binding, size| WgslUniformBinding { name: named(name), kind, group, binding, size };
        WgslBindingTable {
            resource_group: 2,
            uniforms: vec![
                uniform("draw_pass", WgslUniformKind::DrawPass, 0, 0, 256),
                uniform("draw_list", WgslUniformKind::DrawList, 0, 1, 64),
                uniform("draw_call", WgslUniformKind::DrawCall, 0, 2, 16),
                uniform("_mp_dyn_uniforms", WgslUniformKind::User, 0, 3, 32),
                uniform("_mp_scope_uniforms", WgslUniformKind::Live, 0, 4, 48),
                uniform("glow", WgslUniformKind::Custom, 2, 5, 80),
            ],
            textures: vec![
                WgslTextureBinding { name: named("image"), binding: 0, dim: WgslTextureDim::D2, depth: false, filterable: true, xr_depth: false },
                WgslTextureBinding { name: named("shadow"), binding: 1, dim: WgslTextureDim::D2Array, depth: true, filterable: false, xr_depth: false },
                WgslTextureBinding { name: named("sky"), binding: 2, dim: WgslTextureDim::CubeArray, depth: false, filterable: false, xr_depth: false },
                WgslTextureBinding { name: named("xr_depth"), binding: 3, dim: WgslTextureDim::D2Array, depth: true, filterable: false, xr_depth: true },
            ],
            samplers: vec![
                WgslSamplerBinding { index: 1, binding: 4, filtering: false, compare: true },
                WgslSamplerBinding { index: 0, binding: 5, filtering: true, compare: false },
            ],
            storage_buffers: vec![WgslStorageBinding { name: named("points"), binding: 6 }],
            instance: Some((1, 0)),
        }
    }

    #[test]
    fn wgsl_binding_table_converts_to_the_message() {
        let samplers = [
            sampler(SamplerFilter::Linear, SamplerAddress::MirroredRepeat, false, 8),
            sampler(SamplerFilter::Nearest, SamplerAddress::ClampToEdge, true, 1),
        ];
        let wire = WWgslBindingTable::from_table(&table(), 0, &samplers).unwrap();
        assert_eq!(wire.resource_group, 2);
        assert_eq!(
            wire.uniforms.iter().map(|u| (u.name.as_str(), u.kind, u.group, u.binding, u.std140_size)).collect::<Vec<_>>(),
            [
                ("draw_pass", 0, 0, 0, 256),
                ("draw_list", 1, 0, 1, 64),
                ("draw_call", 2, 0, 2, 16),
                ("_mp_dyn_uniforms", 3, 0, 3, 32),
                ("_mp_scope_uniforms", 4, 0, 4, 48),
                ("glow", 5, 2, 5, 80),
            ]
        );
        assert_eq!(
            wire.textures,
            [
                WWgslTextureBinding { slot: 0, group: 2, binding: 0, dim: 0, depth: false, filterable: true, xr_depth: false },
                WWgslTextureBinding { slot: 1, group: 2, binding: 1, dim: 1, depth: true, filterable: false, xr_depth: false },
                WWgslTextureBinding { slot: 2, group: 2, binding: 2, dim: 4, depth: false, filterable: false, xr_depth: false },
                WWgslTextureBinding { slot: u32::MAX, group: 2, binding: 3, dim: 1, depth: true, filterable: false, xr_depth: true },
            ]
        );
        assert_eq!(
            wire.samplers,
            [
                WWgslSamplerBinding { group: 2, binding: 4, filtering: false, compare: true, index: 1, filter: 0, address: 1, anisotropy: 1 },
                WWgslSamplerBinding { group: 2, binding: 5, filtering: true, compare: false, index: 0, filter: 1, address: 3, anisotropy: 8 },
            ]
        );
        assert_eq!(wire.storage_buffers, [WWgslStorageBinding { name: "points".into(), group: 2, binding: 6 }]);
        assert!(wire.has_instance_buffer);
        assert_eq!((wire.instance_group, wire.instance_binding), (1, 0));

        // texture slots count from the module's first texture binding
        let shifted = WgslBindingTable {
            textures: table().textures.into_iter().map(|t| WgslTextureBinding { binding: t.binding + 7, ..t }).collect(),
            instance: None,
            ..table()
        };
        let wire = WWgslBindingTable::from_table(&shifted, 7, &samplers).unwrap();
        assert_eq!(wire.textures.iter().map(|t| t.slot).collect::<Vec<_>>(), [0, 1, 2, u32::MAX]);
        assert!(!wire.has_instance_buffer);
        assert!(WWgslBindingTable::from_table(&table(), 0, &samplers[..1]).is_err());
        assert!(WWgslBindingTable::from_table(&table(), 1, &samplers).is_err());
    }

    #[test]
    fn wgsl_geometry_reads_whole_words() {
        let attribs = wgsl_geometry_attribs(6, 24);
        assert_eq!(
            attribs.iter().map(|a| (a.name.as_str(), a.offset, a.size, a.stride, a.integer)).collect::<Vec<_>>(),
            [("packed_geometry_0", 0, 4, 24, 1), ("packed_geometry_1", 16, 2, 24, 1)]
        );
        assert!(attribs.iter().all(|a| a.gl_type == DrawShaderAttrFormat::U32x1.gl_type_code() && a.normalized == 0));
        assert!(wgsl_geometry_attribs(0, 0).is_empty());
    }

    #[test]
    fn mip_levels_count_the_levels_the_data_holds() {
        use crate::texture::CompressedTextureFormat;
        let texels = |w: usize, h: usize| w * h;
        // 8x4: 32 + 8 + 2 + 1 texels for levels 0..=3.
        assert_eq!(web_mip_levels(8, 4, Some(3), 43, texels), 4);
        assert_eq!(web_mip_levels(8, 4, Some(3), 42, texels), 3);
        assert_eq!(web_mip_levels(8, 4, Some(9), 43, texels), 4);
        assert_eq!(web_mip_levels(8, 4, None, 43, texels), 1);
        assert_eq!(web_mip_levels(8, 4, Some(3), 0, texels), 1);
        // 16x8 BC7: 8, 2, 1, 1 blocks of 16 bytes.
        assert_eq!(web_mip_levels(16, 8, Some(3), 12 * 16, CompressedTextureFormat::level_bytes), 4);
        assert_eq!(web_mip_levels(16, 8, Some(3), 11 * 16, CompressedTextureFormat::level_bytes), 3);
        // 12x20, 6x10, 3x5, 1x2, 1x1: 15, 6, 2, 1, 1 blocks.
        assert_eq!(web_mip_levels(12, 20, Some(4), 25 * 16, CompressedTextureFormat::level_bytes), 5);
        assert_eq!(web_mip_levels(12, 20, Some(4), 24 * 16, CompressedTextureFormat::level_bytes), 4);
        assert_eq!(
            [CompressedTextureFormat::Bc7, CompressedTextureFormat::Bc5, CompressedTextureFormat::Astc4x4].map(web_compressed_format_code),
            [0, 1, 2]
        );
    }

    #[test]
    fn single_channel_float_images_reach_the_page_as_their_own_command() {
        let js = FromWasmAllocTextureImage2D_Rf32::to_js_code();
        assert!(js.contains("app.FromWasmAllocTextureImage2D_Rf32(args.FromWasmAllocTextureImage2D_Rf32);"), "{js}");
        // texture_id, width, height, then the slice's address and its length in floats
        let words = [4 | 3 << 32, 2 | 5000 << 32, 6];
        let mut inp = ToWasmMsgRef::from_words(&words, 0);
        let msg = FromWasmAllocTextureImage2D_Rf32::read_from_wasm(&mut inp);
        assert_eq!((msg.texture_id, msg.width, msg.height, msg.data.ptr, msg.data.len), (4, 3, 2, 5000, 6));
        assert_eq!(inp.u32_offset, 5);
    }

    #[test]
    fn draw_state_bits_are_the_pages() {
        let over = DrawShaderBlendOp::Over;
        let bits = |options: &CxDrawShaderOptions, format, blend| web_draw_state_bits(options, format, blend);
        let plain = CxDrawShaderOptions::default();
        assert_eq!(bits(&plain, DrawShaderColorFormat::Bgra8Unorm, over), 0b101);
        assert_eq!(bits(&plain, DrawShaderColorFormat::Rgba16F, over), 0b001, "a raw target takes no blending");
        assert_eq!(bits(&plain, DrawShaderColorFormat::Rgba16F, DrawShaderBlendOp::Add), 0b10101);
        let culled = CxDrawShaderOptions { depth_write: false, depth_test_greater: true, alpha_blend: false, cull_mode: CullMode::Front, ..plain };
        assert_eq!(bits(&culled, DrawShaderColorFormat::Bgra8Unorm, DrawShaderBlendOp::Max), 0b1001010);
    }

    #[test]
    fn compile_webgpu_shader_round_trips_to_the_page() {
        let samplers = [
            sampler(SamplerFilter::Linear, SamplerAddress::Repeat, false, 4),
            sampler(SamplerFilter::Nearest, SamplerAddress::ClampToZero, true, 1),
        ];
        let msg = FromWasmCompileWebGpuShader {
            shader_id: 3,
            name: "DrawQuad".into(),
            wgsl: "enable f16;\n@vertex fn vertex_main() {}\n".into(),
            uses_f16: true,
            color_format: web_color_format_code(DrawShaderColorFormat::Rgba16F),
            blend_op: 2,
            outputs: 1,
            draw_state: 21,
            prewarm: true,
            geometry_slots: 6,
            instance_slots: 11,
            geom_attribs: wgsl_geometry_attribs(6, 24),
            bindings: WWgslBindingTable::from_table(&table(), 0, &samplers).unwrap(),
        };
        let mut no_data = |_: &[u8]| 0;
        let mut out = ToWasmWriter::new(&mut no_data);
        msg.write_to_wasm(&mut out);
        let written = out.u32s.len();
        let words = out.into_words();
        let mut inp = ToWasmMsgRef::from_words(&words, 2);
        assert_eq!(FromWasmCompileWebGpuShader::read_from_wasm(&mut inp), msg);
        assert_eq!(inp.u32_offset, written);
        assert_eq!(msg.color_format, 3);
    }
}
