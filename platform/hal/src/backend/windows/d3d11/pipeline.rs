//! Pipelines: the HLSL of a `PipelineCreate` compiled with D3DCompile on the compile worker
//! (DXBC cached on disk), its shaders, input layout and sampler states. Moved from
//! os/windows/d3d11.rs (`CxOsDrawShader::new`, `get_or_compile_shader_bytes`,
//! `d3d_compile_hlsl`, the DXBC cache); Cx's shader compiler made the HLSL, nothing is composed
//! or parsed here: the texture shapes and sampler states come with the payload.

use super::device::{hr, Device};
use crate::hlsl::HlslPipeline;
use crate::types::*;
use makepad_windows_sys::core::{PCSTR, PCWSTR, PWSTR};
use makepad_windows_sys::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use makepad_windows_sys::Win32::Graphics::Direct3D11::*;
use makepad_windows_sys::Win32::Graphics::Dxgi::Common::*;
use makepad_windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// A compiled pipeline: everything a draw binds besides its resources.
pub struct Program {
    pub vs: ID3D11VertexShader,
    pub ps: ID3D11PixelShader,
    /// none for a shader without geometry inputs
    pub layout: Option<ID3D11InputLayout>,
    pub samplers: Vec<Option<ID3D11SamplerState>>,
    /// texture shapes in register order
    pub textures: Vec<u32>,
    /// `PipelineDesc::bindings`
    pub bindings: Vec<u32>,
    pub storage: Vec<StorageBinding>,
    /// geometry vertex stride in bytes
    pub stride: u32,
    pub desc: PipelineDesc,
    pub render_state: Option<RenderStateDesc>,
}

impl Program {
    pub fn slot(&self, which: usize) -> Option<u32> {
        self.bindings.get(which).copied().filter(|v| *v != pipeline_binding::NONE)
    }
    /// The t register of the instance words: after the textures (shader_ir_hlsl).
    pub fn instance_slot(&self) -> Option<u32> {
        (self.desc.instance_stride > 0).then_some(self.textures.len() as u32)
    }
}

/// What a program is compiled from, kept so a device reset can build it again on the new device.
pub struct PipeSrc {
    pub code: HlslPipeline,
    pub stages: [Vec<u8>; 2],
    pub desc: PipelineDesc,
    pub render_state: Option<RenderStateDesc>,
    pub bindings: Vec<u32>,
    pub storage: Vec<StorageBinding>,
    pub layout: Vec<u32>,
    pub name: String,
}

impl PipeSrc {
    /// Pipelines that compile to the same program share it (the desc fields the program reads).
    pub fn same_program(&self, o: &PipeSrc) -> bool {
        self.code == o.code
            && self.stages == o.stages
            && self.bindings == o.bindings
            && self.layout == o.layout
            && self.storage == o.storage
            && self.render_state == o.render_state
            && self.desc.color_formats == o.desc.color_formats
            && (self.desc.blend, self.desc.flags, self.desc.instance_stride, self.desc.outputs) == (o.desc.blend, o.desc.flags, o.desc.instance_stride, o.desc.outputs)
    }
    /// The program map's key (collisions are told apart by `same_program`).
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.code.hash(&mut h);
        self.stages.hash(&mut h);
        self.bindings.hash(&mut h);
        self.layout.hash(&mut h);
        self.render_state.hash(&mut h);
        self.desc.color_formats.hash(&mut h);
        (self.desc.blend, self.desc.flags, self.desc.instance_stride, self.desc.outputs).hash(&mut h);
        h.finish()
    }
}

/// Filled once by the compile worker; the backend reads it without waiting.
pub struct PipeState {
    pub src: Arc<PipeSrc>,
    pub program: OnceLock<Result<Arc<Program>, String>>,
    failure: OnceLock<String>,
    /// bumped when `program` is set (the backend announces Ready / Failed once per change)
    pub epoch: AtomicU64,
}

impl PipeState {
    pub fn new(src: Arc<PipeSrc>) -> Arc<Self> {
        Arc::new(Self { src, program: OnceLock::new(), failure: OnceLock::new(), epoch: AtomicU64::new(0) })
    }
    pub fn ready(&self) -> Option<&Arc<Program>> {
        if self.failure.get().is_some() { return None; }
        self.program.get().and_then(|r| r.as_ref().ok())
    }
    pub fn failure(&self) -> Option<&str> {
        self.failure.get().or_else(|| self.program.get().and_then(|r| r.as_ref().err())).map(|s| s.as_str())
    }
    pub fn fail(&self, reason: String) {
        if self.failure.set(format!("shader `{}`: {reason}", self.src.name)).is_ok() {
            self.epoch.fetch_add(1, Ordering::Release);
        }
    }
    /// It failed for want of memory (an `E_OUTOFMEMORY` in its error), so it may build once there's room.
    pub fn out_of_memory(&self) -> bool {
        self.failure().is_some_and(|e| e.contains(&E_OUTOFMEMORY.to_string()))
    }
}

/// D3D11's input-layout semantic suffix of geometry input `index`: `A`..`Z`, then `AA`, `AB`..
/// The same scheme as the HLSL emitter's `index_to_semantic` (platform/shader shader_ir_draw.rs),
/// so the layout's names match what the vertex shader declares.
fn semantic_suffix(index: usize) -> String {
    const LETTERS: &[u8; 26] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut value = index;
    let mut out = Vec::new();
    loop {
        out.push(LETTERS[value % 26] as char);
        if value < 26 {
            break;
        }
        value = value / 26 - 1;
    }
    out.iter().rev().collect()
}

/// Chunks of an input's float lanes as HLSL expands it into semantics (matrices by column).
fn slot_chunks(slots: usize) -> Vec<usize> {
    match slots {
        0 => Vec::new(),
        9 => vec![3, 3, 3],
        16 => vec![4, 4, 4, 4],
        _ => {
            let mut rem = slots;
            let mut chunks = Vec::new();
            while rem > 0 {
                let chunk = rem.min(4);
                chunks.push(chunk);
                rem -= chunk;
            }
            chunks
        }
    }
}

/// The DXGI format of `lanes` of a geometry input in Cx's `DrawShaderAttrFormat` (by its
/// declaration order: F32x1..4, F16x2, F16x4, U16x2, I16x2, U16x2Norm, I16x2Norm, U8x4Norm,
/// I8x4Norm, U32x1, I32x1).
fn attr_format(format: u32, lanes: usize) -> Option<DXGI_FORMAT> {
    let lanes = lanes.clamp(1, 4);
    Some(match format {
        0..=3 => [DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_R32G32B32A32_FLOAT][lanes - 1],
        4 => DXGI_FORMAT_R16G16_FLOAT,
        5 => DXGI_FORMAT_R16G16B16A16_FLOAT,
        6 => DXGI_FORMAT_R16G16_UINT,
        7 => DXGI_FORMAT_R16G16_SINT,
        8 => DXGI_FORMAT_R16G16_UNORM,
        9 => DXGI_FORMAT_R16G16_SNORM,
        10 => DXGI_FORMAT_R8G8B8A8_UNORM,
        11 => DXGI_FORMAT_R8G8B8A8_SNORM,
        12 => [DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_UINT, DXGI_FORMAT_R32G32B32_UINT, DXGI_FORMAT_R32G32B32A32_UINT][lanes - 1],
        13 => [DXGI_FORMAT_R32_SINT, DXGI_FORMAT_R32G32_SINT, DXGI_FORMAT_R32G32B32_SINT, DXGI_FORMAT_R32G32B32A32_SINT][lanes - 1],
        _ => return None,
    })
}

fn cache_dir() -> Option<&'static std::path::Path> {
    static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("makepad").join("d3d11_shader_cache");
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir)
    })
    .as_deref()
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;

/// FNV-1a over `bytes`, continuing from `hash`.
fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// The compiler the process loaded: a hash of the D3DCOMPILER_47.dll file's bytes (a Windows
/// update replaces it, and the bytecode it makes with it). `None` (it cannot be read): no cache.
fn compiler_identity() -> Option<u64> {
    static ID: OnceLock<Option<u64>> = OnceLock::new();
    *ID.get_or_init(|| {
        let name: Vec<u16> = "D3DCOMPILER_47.dll\0".encode_utf16().collect();
        let module = unsafe { GetModuleHandleW(Some(PCWSTR(name.as_ptr()))) }.ok()?;
        let mut path = vec![0u16; 2048];
        let len = unsafe { GetModuleFileNameW(Some(module), PWSTR(path.as_mut_ptr()), path.len() as u32) } as usize;
        if len == 0 || len >= path.len() {
            return None;
        }
        let bytes = std::fs::read(String::from_utf16(&path[..len]).ok()?).ok()?;
        Some(fnv(FNV_OFFSET, &bytes))
    })
}

/// The cache key of one stage: everything its bytecode depends on (the compiler, the target, the
/// entry point, the flag word, the source).
fn stage_key(compiler: u64, target: &str, entry: &str, flags: u32, hlsl: &str) -> u64 {
    let mut hash = fnv(FNV_OFFSET, &compiler.to_le_bytes());
    for part in [target.as_bytes(), entry.as_bytes(), &flags.to_le_bytes()] {
        hash = fnv(hash, &(part.len() as u32).to_le_bytes());
        hash = fnv(hash, part);
    }
    fnv(hash, hlsl.as_bytes())
}

/// Where one stage's bytecode is cached.
fn cache_path(target: &str, entry: &str, hlsl: &str, precise: bool) -> Option<std::path::PathBuf> {
    let key = stage_key(compiler_identity()?, target, entry, compile_flags(precise), hlsl);
    Some(cache_dir()?.join(format!("{key:016x}.dxbc")))
}

/// A complete DXBC container: `DXBC`, digest, version, its own total size. The cache is shared
/// by processes, so a file can be another's partial write.
fn is_complete_dxbc(bytes: &[u8]) -> bool {
    if bytes.len() < 32 || !bytes.starts_with(b"DXBC") {
        return false;
    }
    u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]) as usize == bytes.len()
}

/// Writes a temporary file and renames it into place: readers see all of an entry or none.
fn publish(path: &std::path::Path, bytes: &[u8]) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// One stage through FXC. Optimisation is skipped: FXC's optimiser makes UI shaders take
/// seconds; the gain at run time is small (the old backend's measured choice).
/// `precise`: a precise-math pipeline (`pipeline_flags::PRECISE`) also compiles with IEEE
/// strictness (its source marks its float locals `precise`, so no op fuses into a mad).
fn compile_stage(target: &str, entry: &str, hlsl: &str, precise: bool) -> Result<Vec<u8>, String> {
    let target = format!("{target}\0");
    let entry = format!("{entry}\0");
    unsafe {
        let mut blob = None;
        let mut errors = None;
        let result = D3DCompile(
            hlsl.as_ptr() as *const _,
            hlsl.len(),
            Some(PCSTR(b"makepad_shader\0".as_ptr())),
            None,
            None,
            Some(PCSTR(entry.as_ptr())),
            PCSTR(target.as_ptr()),
            compile_flags(precise),
            0,
            &mut blob,
            Some(&mut errors),
        );
        if result.is_ok() {
            if let Some(blob) = blob {
                return Ok(std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec());
            }
        }
        let log = errors.map(|e| String::from_utf8_lossy(std::slice::from_raw_parts(e.GetBufferPointer() as *const u8, e.GetBufferSize())).into_owned());
        Err(log.unwrap_or_else(|| format!("D3DCompile {}: {:?}", target.trim_end_matches('\0'), result.err())))
    }
}

/// The D3DCompile flag word of a stage (see [`compile_stage`]).
fn compile_flags(precise: bool) -> u32 {
    const SKIP_OPTIMIZATION: u32 = 1 << 2;
    const BACKWARDS_COMPATIBILITY: u32 = 1 << 12;
    const IEEE_STRICTNESS: u32 = 1 << 13;
    SKIP_OPTIMIZATION | BACKWARDS_COMPATIBILITY | if precise { IEEE_STRICTNESS } else { 0 }
}

fn stage_bytes(target: &str, entry: &str, hlsl: &str, precise: bool) -> Result<Vec<u8>, String> {
    if let Some(path) = cache_path(target, entry, hlsl, precise) {
        if let Ok(bytes) = std::fs::read(&path) {
            if is_complete_dxbc(&bytes) {
                return Ok(bytes);
            }
        }
        let bytes = compile_stage(target, entry, hlsl, precise)?;
        publish(&path, &bytes);
        return Ok(bytes);
    }
    compile_stage(target, entry, hlsl, precise)
}

/// Line-numbered source for a compile error.
fn numbered(src: &str) -> String {
    src.lines().enumerate().map(|(i, l)| format!("{}:{l}\n", i + 1)).collect()
}

/// E_OUTOFMEMORY
const E_OUTOFMEMORY: makepad_windows_sys::core::HRESULT = makepad_windows_sys::core::HRESULT(0x8007000Eu32 as i32);

/// `MAKEPAD_HLSL_DUMP=<dir>`: every pipeline's source, by a hash of it (compile diagnosis).
fn dump(hlsl: &str) {
    if let Some(dir) = std::env::var_os("MAKEPAD_HLSL_DUMP") {
        let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{:016x}.hlsl", fnv(FNV_OFFSET, hlsl.as_bytes()))), hlsl);
    }
}

/// Compiles and creates a compute kernel's shader (any thread: no immediate-context work), its
/// bytecode cached as a draw pipeline's stages are.
pub fn build_compute(dev: &Device, hlsl: &str, dxbc: &[u8], precise: bool, name: &str) -> Result<ID3D11ComputeShader, String> {
    dump(hlsl);
    let create = |bytes: &[u8]| unsafe {
        let mut cs = None;
        dev.device.CreateComputeShader(bytes, None, Some(&mut cs)).map(|_| cs)
    };
    if !dxbc.is_empty() {
        match create(dxbc) {
            Ok(Some(cs)) => return Ok(cs),
            Err(e) if dev.check_lost() || e == E_OUTOFMEMORY => return Err(hr("CreateComputeShader", e)),
            _ => {}
        }
    }
    let bytes = stage_bytes("cs_5_0", "kernel_main", hlsl, precise).map_err(|e| format!("compute kernel `{name}`:\n{e}"))?;
    let cs = match create(&bytes) {
        Ok(cs) => cs,
        // a removed device or exhausted memory is not the bytecode's fault
        Err(e) if dev.check_lost() || e == E_OUTOFMEMORY => return Err(hr("CreateComputeShader", e)),
        Err(e) => {
            // a live device rejected the bytecode itself (a stale or foreign cache entry)
            eprintln!("[hal-d3d11] the device rejected cached bytecode of `{name}` ({e}); recompiling");
            if let Some(path) = cache_path("cs_5_0", "kernel_main", hlsl, precise) {
                let _ = std::fs::remove_file(path);
            }
            let bytes = compile_stage("cs_5_0", "kernel_main", hlsl, precise).map_err(|e| format!("compute kernel `{name}`:\n{e}"))?;
            let cs = create(&bytes).map_err(|e| hr("CreateComputeShader of freshly compiled bytecode", e))?;
            if let Some(path) = cache_path("cs_5_0", "kernel_main", hlsl, precise) { publish(&path, &bytes); }
            cs
        }
    };
    cs.ok_or_else(|| format!("compute kernel `{name}`: CreateComputeShader returned nothing"))
}

/// Compiles and creates a pipeline (any thread: no immediate-context work).
pub fn build(dev: &Device, src: &PipeSrc) -> Result<Arc<Program>, String> {
    let (desc, render_state, name) = (src.desc, src.render_state, &src.name);
    let vertex_layout = &src.layout;
    if desc.blend & (pipeline_blend::ADD | pipeline_blend::RAW) == pipeline_blend::ADD {
        for (i, f) in desc.all_color_formats(render_state.as_ref()).into_iter().enumerate() {
            if desc.outputs & (1 << i) != 0 && dev.blendable & (1u64.checked_shl(f).unwrap_or(0)) == 0 {
                return Err(format!("shader `{name}`: blend_op: @Add requires D3D11_FORMAT_SUPPORT_BLENDABLE for target format {f}"));
            }
        }
    }
    let code = &src.code;
    let hlsl = &code.source;
    let precise = desc.flags & pipeline_flags::PRECISE != 0;
    dump(hlsl);
    // geometry inputs: stride in bytes, then (byte offset, format, lane count) each
    let stride = vertex_layout.first().copied().unwrap_or(0);
    let mut names: Vec<Vec<u8>> = Vec::new();
    let mut elements: Vec<(usize, u32, DXGI_FORMAT, u32)> = Vec::new();
    for (i, input) in vertex_layout.get(1..).unwrap_or(&[]).chunks_exact(3).enumerate() {
        let (offset, fmt, lanes) = (input[0], input[1], input[2] as usize);
        names.push(format!("GEOM{}\0", semantic_suffix(i)).into_bytes());
        let mut lane = 0usize;
        for (chunk_index, chunk) in slot_chunks(lanes).into_iter().enumerate() {
            let f = attr_format(fmt, chunk).ok_or_else(|| format!("geometry input {i}: unknown attribute format {fmt}"))?;
            elements.push((names.len() - 1, chunk_index as u32, f, offset + lane as u32 * 4));
            lane += chunk;
        }
    }
    let layout_desc: Vec<D3D11_INPUT_ELEMENT_DESC> = elements
        .iter()
        .map(|(n, index, f, offset)| D3D11_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(names[*n].as_ptr()),
            SemanticIndex: *index,
            Format: *f,
            InputSlot: 0,
            AlignedByteOffset: *offset,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        })
        .collect();
    let create = |vs_bytes: &[u8], ps_bytes: &[u8]| unsafe {
        // SAFETY: names live through CreateInputLayout and all slices span their bytecode.
        let (mut vs, mut ps, mut layout) = (None, None, None);
        dev.device.CreateVertexShader(vs_bytes, None, Some(&mut vs))?;
        dev.device.CreatePixelShader(ps_bytes, None, Some(&mut ps))?;
        if !layout_desc.is_empty() {
            dev.device.CreateInputLayout(&layout_desc, vs_bytes, Some(&mut layout))?;
        }
        Ok::<_, makepad_windows_sys::core::HRESULT>((vs, ps, layout))
    };
    let try_bytes = |vs: &[u8], ps: &[u8]| match create(vs, ps) {
        Ok(program) => Ok(Some(program)),
        Err(e) if dev.check_lost() || e == E_OUTOFMEMORY => Err(hr("create D3D11 program", e)),
        Err(_) => Ok(None),
    };
    let direct = if src.stages.iter().all(|s| !s.is_empty()) {
        try_bytes(&src.stages[0], &src.stages[1])?
    } else { None };
    let (vs, ps, layout) = if let Some(program) = direct { program } else {
        let stages = [("vs_5_0", "vertex_main"), ("ps_5_0", "pixel_main")];
        let cached = |(target, entry)| stage_bytes(target, entry, hlsl, precise)
            .map_err(|e| format!("shader `{name}` ({target}):\n{e}\n{}", numbered(hlsl)));
        let vs = cached(stages[0])?;
        let ps = cached(stages[1])?;
        if let Some(program) = try_bytes(&vs, &ps)? { program } else {
            // Recover from a complete but stale cache entry on a live device.
            for (target, entry) in stages {
                if let Some(path) = cache_path(target, entry, hlsl, precise) { let _ = std::fs::remove_file(path); }
            }
            let vs = compile_stage("vs_5_0", "vertex_main", hlsl, precise)?;
            let ps = compile_stage("ps_5_0", "pixel_main", hlsl, precise)?;
            let program = create(&vs, &ps).map_err(|e| hr("create FXC program and input layout", e))?;
            for ((target, entry), bytes) in stages.into_iter().zip([vs, ps]) {
                if let Some(path) = cache_path(target, entry, hlsl, precise) { publish(&path, &bytes); }
            }
            program
        }
    };
    let mut samplers = Vec::new();
    for s in &code.samplers {
        samplers.push(sampler_state(dev, s)?);
    }
    if code.textures.len() + desc.instance_stride.min(1) as usize > D3D11_COMMONSHADER_INPUT_RESOURCE_SLOT_COUNT as usize {
        return Err(format!("`{name}` binds {} textures; D3D11 has {} shader-resource slots", code.textures.len(), D3D11_COMMONSHADER_INPUT_RESOURCE_SLOT_COUNT));
    }
    if samplers.len() > D3D11_COMMONSHADER_SAMPLER_SLOT_COUNT as usize {
        return Err(format!("`{name}` declares {} samplers; D3D11 has {}", samplers.len(), D3D11_COMMONSHADER_SAMPLER_SLOT_COUNT));
    }
    Ok(Arc::new(Program {
        vs: vs.ok_or("CreateVertexShader returned nothing")?,
        ps: ps.ok_or("CreatePixelShader returned nothing")?,
        layout,
        samplers,
        textures: code.textures.clone(),
        storage: src.storage.clone(),
        bindings: src.bindings.clone(),
        stride,
        desc,
        render_state,
    }))
}

/// The sampler state a draw's or a kernel's sampler `s` describes.
pub(super) fn sampler_state(dev: &Device, s: &crate::spirv::SpirvSampler) -> Result<Option<ID3D11SamplerState>, String> {
    let address = match s.address {
        0 => D3D11_TEXTURE_ADDRESS_WRAP,
        1 => D3D11_TEXTURE_ADDRESS_CLAMP,
        2 => D3D11_TEXTURE_ADDRESS_BORDER,
        _ => D3D11_TEXTURE_ADDRESS_MIRROR,
    };
    // `s.anisotropy` is not applied here yet: D3D11_FILTER_ANISOTROPIC is not among the generated
    // bindings (libs/windows/sys, tools/winbind/apis.txt), so an anisotropic request filters
    // trilinearly on D3D11, as on a device without anisotropy.
    let filter = match (s.filter, s.compare) {
        (0, false) => D3D11_FILTER_MIN_MAG_MIP_POINT,
        (_, false) => D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        (0, true) => D3D11_FILTER_COMPARISON_MIN_MAG_MIP_POINT,
        (_, true) => D3D11_FILTER_COMPARISON_MIN_MAG_MIP_LINEAR,
    };
    let d = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: address,
        AddressV: address,
        AddressW: address,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: if s.compare { D3D11_COMPARISON_LESS_EQUAL } else { D3D11_COMPARISON_NEVER },
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
    };
    let mut out = None;
    unsafe { dev.device.CreateSamplerState(&d, Some(&mut out)) }.map_err(|e| hr("CreateSamplerState", e))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stage's cache entry is exact: nothing its bytecode depends on can change and still hit it.
    #[test]
    fn a_stage_key_changes_with_everything_the_bytecode_depends_on() {
        let base = stage_key(1, "vs_5_0", "vertex_main", 0, "a");
        assert_eq!(base, stage_key(1, "vs_5_0", "vertex_main", 0, "a"));
        assert_ne!(base, stage_key(2, "vs_5_0", "vertex_main", 0, "a"), "the compiler");
        assert_ne!(base, stage_key(1, "ps_5_0", "vertex_main", 0, "a"), "the target");
        assert_ne!(base, stage_key(1, "vs_5_0", "pixel_main", 0, "a"), "the entry point");
        assert_ne!(base, stage_key(1, "vs_5_0", "vertex_main", 1, "a"), "the flag word");
        assert_ne!(base, stage_key(1, "vs_5_0", "vertex_main", 0, "b"), "the source");
        assert_ne!(stage_key(1, "ab", "c", 0, "a"), stage_key(1, "a", "bc", 0, "a"), "a byte moved between parts");
    }

    /// The process has the compiler it compiles with loaded, so the cache has its identity: without
    /// one, nothing is cached and every start compiles every pipeline again.
    #[test]
    fn the_compiler_has_an_identity() {
        assert!(compiler_identity().is_some());
    }
}
