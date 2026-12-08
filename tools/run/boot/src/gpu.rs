//! Reflection and packets, using the same shader compiler and HAL ABI as the app.
use makepad_hal::{
    buffer_kind, dialect, format, pipeline_binding as binding, pipeline_blend, Attr, CmdWriter, Draw, Id, Inst,
    PipelineDesc,
};
use makepad_script::{
    id,
    pod::ScriptPodTy,
    shader_compile::{compile_shader, ShaderCompileOptions},
    shader_reflection::DrawShaderDesc,
    LiveId, NoTrap, ScriptHeap, ScriptObject, ScriptValue, ScriptVm,
};
use makepad_shader::{
    shader_backend::ShaderBackend,
    shader_output::{SamplerAddress, SamplerCoord, SamplerFilter, ShaderIoKind, TextureType},
    uniform_packing::UniformPacking,
};

pub const VERTICES: Id = Id::new(0, 1);
pub const INDICES: Id = Id::new(1, 1);

/// One retained buffer per draw site. Several sites can draw the same pipeline in one packet.
#[cfg(feature = "desktop")]
pub enum DrawSite {
    PausedApp, ViewBand, ViewIcon, ViewGlyphs,
    Ring, Tooltip, TooltipGlyphs,
    BakePut, BakeTake, BlurHalf, BlurQuarterX, BlurQuarter,
    BlurredApp, CaptionApp, SharpApp, FieldButtons, FieldGlyphs, Lattice,
}

#[cfg(feature = "desktop")]
pub struct InstanceBuffers([InstanceBuffer; DrawSite::Lattice as usize + 1]);

#[cfg(feature = "desktop")]
impl InstanceBuffers {
    pub fn new() -> Self {
        // Buffer slots 0 and 1 hold the quad, and field.rs owns slots 2 through 22.
        Self(std::array::from_fn(|i| InstanceBuffer { id: Id::new(23 + i as u32, 0), capacity: 0, bytes: Vec::new() }))
    }

    pub fn get(&mut self, site: DrawSite) -> &mut InstanceBuffer {
        &mut self.0[site as usize]
    }

    pub fn restore(&self, writer: &mut CmdWriter) {
        // The HAL recreated storage under the same ids. A kept badge can replay before its next redraw.
        for buffer in &self.0 {
            if buffer.capacity != 0 {
                writer.buffer_update(buffer.id, 0, &buffer.bytes);
            }
        }
    }

    pub fn release(&mut self, writer: &mut CmdWriter) {
        for buffer in &mut self.0 {
            if buffer.capacity != 0 {
                writer.buffer_destroy(buffer.id);
                buffer.capacity = 0;
                buffer.bytes = Vec::new();
            }
        }
    }
}

pub struct InstanceBuffer {
    id: Id,
    capacity: u64,
    bytes: Vec<u8>,
}

impl InstanceBuffer {
    pub(crate) fn new(id: Id) -> Self {
        Self {
            id,
            capacity: 0,
            bytes: Vec::new(),
        }
    }

    pub(crate) fn release(&mut self, writer: &mut CmdWriter) {
        if self.capacity != 0 {
            writer.buffer_destroy(self.id);
            self.capacity = 0;
            self.bytes.clear();
        }
    }

    fn write(&mut self, writer: &mut CmdWriter, data: &[f32], stride: usize) -> u32 {
        if data.is_empty() || stride == 0 {
            return 0;
        }
        let size = std::mem::size_of_val(data) as u64;
        if size > self.capacity {
            if self.capacity != 0 {
                writer.buffer_destroy(self.id);
            }
            self.id.gen += 1;
            self.capacity = size.next_power_of_two();
            writer.buffer_create(self.id, buffer_kind::INSTANCE, self.capacity, Attr::default());
        }
        self.bytes.clear();
        self.bytes.extend(data.iter().flat_map(|v| v.to_le_bytes()));
        writer.buffer_update(self.id, 0, &self.bytes);
        (data.len() / stride) as u32
    }
}

#[derive(PartialEq)]
pub struct Field {
    name: LiveId,
    offset: usize,
    slots: usize,
}

#[derive(Default)]
pub struct Record {
    fields: Vec<Field>,
    pub defaults: Vec<f32>,
}

impl Record {
    fn push(&mut self, name: LiveId, slots: usize, packing: UniformPacking, value: Vec<f32>) {
        let mut end = self.defaults.len();
        let offset = packing.place(&mut end, slots);
        self.defaults.resize(end, 0.0);
        self.defaults[offset..offset + slots].copy_from_slice(&value);
        self.fields.push(Field {
            name,
            offset,
            slots,
        });
    }

    /// Whether a record of `other` reads the same as one of this (the same fields at the same
    /// places): one buffer of records feeds both pipelines.
    pub fn same_layout(&self, other: &Record) -> bool {
        self.fields == other.fields && self.defaults.len() == other.defaults.len()
    }

    fn align(&mut self) {
        self.defaults
            .resize(self.defaults.len().next_multiple_of(4), 0.0);
    }

    pub fn write(&self, values: &[(LiveId, &[f32])], out: &mut Vec<f32>) {
        let start = out.len();
        out.extend_from_slice(&self.defaults);
        for (name, value) in values {
            if let Some(field) = self.fields.iter().find(|field| field.name == *name) {
                assert_eq!(field.slots, value.len(), "boot shader input {name}");
                out[start + field.offset..start + field.offset + field.slots]
                    .copy_from_slice(value);
            }
        }
    }
}

pub struct Pipeline {
    pub id: Id,
    pub ready: bool,
    pub instances: Record,
    pub uniforms: Record,
    scope: Vec<f32>,
    /// the 2D textures the shader samples, in the order it declares them (a draw binds its
    /// texture ids in this order)
    pub textures: Vec<LiveId>,
    opaque: bool,
    blob: Vec<u8>,
}

#[cfg(feature = "desktop")]
pub fn number(value: ScriptValue) -> Option<f64> {
    value.as_number()
}

#[cfg(not(feature = "desktop"))]
fn number(value: ScriptValue) -> Option<f64> {
    value.as_number()
}

/// IO markers carry their default in their prototype. No Rust shader source or
/// a second copy of the shader's layout is needed to build a record.
fn floats(heap: &ScriptHeap, mut value: ScriptValue, slots: usize) -> Vec<f32> {
    while let Some(object) = value.as_object() {
        value = heap.proto(object);
    }
    if let Some(color) = value.as_color() {
        return color
            .to_be_bytes()
            .iter()
            .take(slots)
            .map(|v| *v as f32 / 255.0)
            .collect();
    }
    if let Some(value) = number(value) {
        return vec![value as f32; slots];
    }
    if let Some(pod) = value.as_pod() {
        let (_, words) = heap.pod_data(pod);
        if words.len() == slots {
            return words.iter().map(|word| f32::from_bits(*word)).collect();
        }
    }
    vec![0.0; slots]
}

#[cfg(feature = "desktop")]
pub fn color(heap: &ScriptHeap, value: ScriptValue) -> [f32; 4] {
    floats(heap, value, 4)
        .try_into()
        .expect("four colour lanes")
}

impl Pipeline {
    pub fn compile(
        vm: &mut ScriptVm,
        shader: ScriptObject,
        dialect: u32,
        id: Id,
    ) -> Result<Self, String> {
        Self::compile_with(vm, shader, dialect, id, true)
    }

    /// Compile a lean bare-metal boot shader (does not require a `rect: instance(vec4)` field,
    /// allowing fullscreen quads and custom instanced star layouts such as `boot_stars`).
    pub fn compile_baremetal(
        vm: &mut ScriptVm,
        shader: ScriptObject,
        dialect: u32,
        id: Id,
    ) -> Result<Self, String> {
        Self::compile_with(vm, shader, dialect, id, false)
    }

    fn compile_with(
        vm: &mut ScriptVm,
        shader: ScriptObject,
        dialect: u32,
        id: Id,
        require_rect: bool,
    ) -> Result<Self, String> {
        let mut custom_slot = 0u64;
        let (backend, packing) = match dialect {
            dialect::MSL => (ShaderBackend::Metal, UniformPacking::Metal),
            dialect::SPIRV | dialect::GLSL => (ShaderBackend::Glsl, UniformPacking::Std140),
            // the packing the app's HAL client compiles D3D11 shaders with
            dialect::HLSL => (ShaderBackend::Hlsl, UniformPacking::Std140),
            other => {
                let slot = makepad_script::shader_compile::global_draw_dialect_slot(other);
                if slot == 0 {
                    return Err(format!("Unsupported HAL boot shader dialect {other}"));
                }
                custom_slot = slot;
                (ShaderBackend::Metal, UniformPacking::Std140)
            }
        };
        let mut options =
            ShaderCompileOptions::new(backend, false, dialect == dialect::SPIRV, false, false);
        options.uniform_packing = packing;
        options.emit_source = custom_slot == 0;
        // GLES links the complete stages the compiler emits (as the app's HAL client asks)
        options.gles_complete = dialect == dialect::GLSL;
        let mut output = compile_shader(vm, shader, &options);
        if output.has_errors() {
            return Err(output.error_report().into());
        }
        if custom_slot != 0 {
            output.build_dialect(vm, custom_slot);
            if output.dialect_code().is_none() {
                return Err(format!(
                    "Boot shader dialect {dialect} compile failed: {}",
                    output.dialect_error()
                ));
            }
        }
        let desc = DrawShaderDesc::from_output(vm.heap(), &output);
        let heap = vm.heap();
        let mut instances = Record::default();
        let mut uniforms = Record::default();
        let mut scope = Record::default();
        // A draw supplies one id per logical texture, in declaration order.
        let mut textures = Vec::new();
        let mut geometry = false;
        let mut vertex = false;
        // the colour outputs the fragment writes (bit i: `fragment_output(i, ..)`)
        let mut outputs = 0u32;
        for io in desc.io() {
            let slots = io.ty().slots();
            if matches!(
                io.kind(),
                ShaderIoKind::DynInstance | ShaderIoKind::Uniform | ShaderIoKind::ScopeUniform
            ) && !matches!(
                io.ty(),
                ScriptPodTy::F32
                    | ScriptPodTy::Vec(
                        makepad_script::pod::ScriptPodVec::Vec2f
                            | makepad_script::pod::ScriptPodVec::Vec3f
                            | makepad_script::pod::ScriptPodVec::Vec4f
                    )
            ) {
                return Err(format!(
                    "Boot shader input {} must be a float or float vector",
                    io.name()
                ));
            }
            match io.kind() {
                ShaderIoKind::DynInstance | ShaderIoKind::Uniform => {
                    // Reject a malformed override while the previous document
                    // still works, before any frame writes these host inputs.
                    let lanes = match io.kind() {
                        ShaderIoKind::DynInstance => match io.name() {
                            n if n == id!(rect)
                                || n == id!(uv)
                                || n == id!(color)
                                || n == id!(clip_rect) =>
                            {
                                Some(4)
                            }
                            n if [
                                id!(atlas_plane),
                                id!(color_glyph),
                                id!(selected),
                                id!(action),
                                id!(pressed),
                            ]
                            .contains(&n) =>
                            {
                                Some(1)
                            }
                            _ => None,
                        },
                        _ => match io.name() {
                            n if n == id!(viewport) => Some(2),
                            n if [id!(insets), id!(phase_marks)].contains(&n) => Some(4),
                            n if [
                                id!(time),
                                id!(from),
                                id!(previous),
                                id!(changed),
                                id!(completed),
                                id!(weight),
                                id!(total_weight),
                                id!(done),
                                id!(total),
                                id!(phase_elapsed),
                                id!(radius),
                                id!(cutoff),
                                id!(dark),
                                id!(reduce_motion),
                                id!(touch),
                                id!(dpi),
                                id!(overlay),
                                id!(phase_last),
                                id!(phase),
                                id!(paused),
                                id!(elapsed),
                                id!(warm),
                            ]
                            .contains(&n) =>
                            {
                                Some(1)
                            }
                            _ => None,
                        },
                    };
                    if lanes.is_some_and(|lanes| lanes != slots) {
                        return Err(format!(
                            "Boot shader input {} has the wrong vector size",
                            io.name()
                        ));
                    }
                    let value = heap.value(shader, io.name().into(), NoTrap);
                    let (record, packing) = if matches!(io.kind(), ShaderIoKind::DynInstance) {
                        (&mut instances, UniformPacking::Tight)
                    } else {
                        (&mut uniforms, packing)
                    };
                    record.push(io.name(), slots, packing, floats(heap, value, slots));
                }
                ShaderIoKind::VertexBuffer => {
                    if geometry
                        || io.name() != id!(geom)
                        || !matches!(
                            io.ty(),
                            ScriptPodTy::Vec(makepad_script::pod::ScriptPodVec::Vec2f)
                        )
                    {
                        return Err("Boot shaders use one geom: vertex_buffer(vec2f)".into());
                    }
                    geometry = true;
                }
                ShaderIoKind::Texture(TextureType::Texture2d) => textures.push(io.name()),
                ShaderIoKind::VertexPosition => vertex = true,
                ShaderIoKind::FragmentOutput(i) if *i < 4 => outputs |= 1 << *i,
                ShaderIoKind::Varying | ShaderIoKind::ScopeUniform => {}
                _ => return Err(format!("Unsupported boot shader IO {}", io.name())),
            }
        }
        let missing_rect = require_rect
            && !instances
                .fields
                .iter()
                .any(|f| f.name == id!(rect) && f.slots == 4);
        if !geometry || !vertex || outputs & 1 == 0 || missing_rect {
            return Err("Boot shader must provide a unit quad, rect: instance(vec4), vertex and fragment output".into());
        }
        for field in desc.scope_uniforms() {
            let value = if let Some(object) = field.source_obj() {
                floats(
                    heap,
                    heap.scope_value(object, field.source_key(), NoTrap),
                    field.slots(),
                )
            } else if let Some(index) = field.table_const() {
                let constant = &desc.table_consts()[index];
                constant.color().map_or_else(
                    || vec![constant.value() as f32; field.slots()],
                    |v| v.to_vec(),
                )
            } else {
                field.fixed().to_vec()
            };
            scope.push(field.shader_name(), field.slots(), packing, value);
        }
        uniforms.align();
        scope.align();
        let mut bindings = vec![binding::NONE; binding::BUFFERS];
        bindings[binding::DYN] = if uniforms.defaults.is_empty() {
            binding::NONE
        } else {
            2
        };
        bindings[binding::SCOPE] = desc
            .uniform_buffer_bindings()
            .scope_uniform_buffer_index()
            .map_or(binding::NONE, |i| i as u32);
        bindings[binding::TEXTURES] = textures.len() as u32;
        let code = if custom_slot != 0 {
            output
                .dialect_code()
                .ok_or("Shader dialect compiler returned no code")?
                .to_vec()
        } else if dialect == dialect::SPIRV {
            let result = output.spirv().ok_or("Shader compiler returned no SPIR-V")?;
            if let Some(error) = result.error() {
                return Err(error.into());
            }
            let stages = result
                .source(0)
                .ok_or("Shader compiler returned no window SPIR-V")?;
            // The HAL's SPIR-V pipeline payload (makepad_hal::spirv), the same one the
            // platform's HAL client sends: the Vulkan backend decodes exactly this.
            let info = stages.info();
            makepad_hal::spirv::SpirvPipeline {
                vertex: stages.vertex().to_vec(),
                fragment: stages.fragment().to_vec(),
                texture_base: info.texture_binding_base(),
                sampler_base: info.sampler_binding_base(),
                depth_binding: info.xr_depth_binding(),
                instance_binding: info.instance_binding().unwrap_or(u32::MAX),
                pick_binding: info.pick_binding().unwrap_or(u32::MAX),
                pick_texture_base: info.pick_texture_base().unwrap_or(u32::MAX),
                sampler_textures: info.sampler_textures().to_vec(),
                // the boot screen never draws into a multiview pass
                xr_vertex: Vec::new(),
                xr_fragment: Vec::new(),
                // 2D textures only (checked above)
                textures: vec![0; textures.len()],
                samplers: desc
                    .samplers()
                    .iter()
                    .map(|sampler| makepad_hal::spirv::SpirvSampler {
                        filter: match sampler.filter {
                            SamplerFilter::Nearest => 0,
                            SamplerFilter::Linear => 1,
                        },
                        address: match sampler.address {
                            SamplerAddress::Repeat => 0,
                            SamplerAddress::ClampToEdge => 1,
                            SamplerAddress::ClampToZero => 2,
                            SamplerAddress::MirroredRepeat => 3,
                        },
                        compare: sampler.compare,
                        pixel: sampler.coord == SamplerCoord::Pixel,
                        anisotropy: sampler.anisotropy as u32,
                    })
                    .collect(),
            }
            .encode()
        } else if dialect == dialect::HLSL {
            // The HAL's HLSL pipeline payload (makepad_hal::hlsl), as the app's HAL client sends
            // it: the one source plus the texture shapes and sampler states D3D11 binds.
            makepad_hal::hlsl::HlslPipeline {
                source: output.combined().to_owned(),
                textures: vec![0; textures.len()],
                samplers: desc
                    .samplers()
                    .iter()
                    .map(|sampler| makepad_hal::spirv::SpirvSampler {
                        filter: match sampler.filter {
                            SamplerFilter::Nearest => 0,
                            SamplerFilter::Linear => 1,
                        },
                        address: match sampler.address {
                            SamplerAddress::Repeat => 0,
                            SamplerAddress::ClampToEdge => 1,
                            SamplerAddress::ClampToZero => 2,
                            SamplerAddress::MirroredRepeat => 3,
                        },
                        compare: sampler.compare,
                        pixel: false,
                        anisotropy: sampler.anisotropy as u32,
                    })
                    .collect(),
            }
            .encode()
        } else if dialect == dialect::GLSL {
            // The HAL's GLES pipeline payload (makepad_hal::glsl), as the app's HAL client builds
            // it (`gl_payload`, platform/src/os/hal/shader.rs): the complete stages, the five
            // uniform blocks, packed vec4 attributes for the geometry and the instance floats
            // (those past the attribute limit come from the instance word texture), the texture
            // by name with its sampler.
            let sources = output
                .view()
                .glsl
                .ok_or("Shader compiler returned no GLSL")?;
            let info = sources.info();
            if info.typed_geometry {
                return Err("Boot shader inputs are floats: no typed attributes".into());
            }
            let mut attributes = Vec::new();
            for (instance, slots, prefix) in [
                (false, info.geometry_slots, "geometry"),
                (true, info.instance_slots, "instance"),
            ] {
                let vec4s = slots.div_ceil(4);
                let count = if instance {
                    info.instance_fetch_from.map_or(vec4s, |from| from.min(vec4s))
                } else {
                    vec4s
                };
                for i in 0..count {
                    attributes.push(makepad_hal::glsl::Attribute {
                        name: format!("packed_{prefix}_{i}"),
                        offset: i as u32 * 16,
                        format: 3,
                        lanes: (slots - i * 4).min(4) as u32,
                        instance,
                    });
                }
            }
            let mut bindings = Vec::with_capacity(desc.glsl_texture_bindings().len());
            for b in desc.glsl_texture_bindings() {
                let sampler = desc.samplers().get(b.sampler_index() as usize).ok_or("invalid boot GLSL sampler index")?;
                bindings.push(makepad_hal::glsl::Texture {
                    name: b.uniform_name().to_owned(),
                    slot: b.texture_slot(),
                    stages: b.stages(),
                    shape: 0,
                    sampler: makepad_hal::spirv::SpirvSampler {
                        filter: match sampler.filter { SamplerFilter::Nearest => 0, SamplerFilter::Linear => 1 },
                        address: match sampler.address {
                            SamplerAddress::Repeat => 0,
                            SamplerAddress::ClampToEdge => 1,
                            SamplerAddress::ClampToZero => 2,
                            SamplerAddress::MirroredRepeat => 3,
                        },
                        compare: sampler.compare,
                        pixel: sampler.coord == SamplerCoord::Pixel,
                        anisotropy: sampler.anisotropy as u32,
                    },
                });
            }
            makepad_hal::glsl::GlslPipeline {
                vertex: sources.vertex().to_owned(),
                fragment: sources.fragment().to_owned(),
                blocks: [
                    "draw_callUniforms",
                    "passUniforms",
                    "draw_listUniforms",
                    "userUniforms",
                    "liveUniforms",
                ]
                .map(String::from)
                .to_vec(),
                attributes,
                textures: bindings,
                pick_twins: Vec::new(),
                vertex_stride: info.geometry_slots as u32 * 4,
                instance_stride: info.instance_slots as u32 * 4,
                instance_texture: info.instance_fetch_from.is_some(),
                pick: false,
            }
            .encode()
        } else {
            output.combined().as_bytes().to_vec()
        };
        // the target's format and blend as the shader declares them, as the platform's draw shaders
        // do (`DrawShaderColorFormat`): `color_format: @Rgba16F` and the like (the default is the
        // window's BGRA8), `blend_op: @Add` (src + dst; any other format writes raw without it)
        let declared = |key: LiveId| heap.value(shader, key.into(), NoTrap).as_id();
        let color_format = match declared(id!(color_format)) {
            None => format::BGRA8,
            Some(f) if f == id!(Bgra8NoBlend) => format::BGRA8,
            Some(f) if f == id!(Rgba16F) => format::RGBA16F,
            Some(f) if f == id!(Rgba32F) => format::RGBA32F,
            Some(f) if f == id!(Rf32) => format::R32F,
            Some(f) if f == id!(Rf16) => format::R16F,
            Some(f) if f == id!(Ru8) => format::R8,
            Some(f) => return Err(format!("Boot shader color_format {f} is not a target format")),
        };
        let raw = declared(id!(color_format)).is_some();
        let blend = match declared(id!(blend_op)) {
            None => 0,
            Some(b) if b == id!(Premul) => 0,
            Some(b) if b == id!(Opaque) => pipeline_blend::RAW,
            Some(b) if b == id!(Add) => pipeline_blend::ADD,
            Some(b) => return Err(format!("Boot shader blend_op {b} is not supported (@Premul, @Opaque, or @Add)")),
        } | if !raw || declared(id!(blend_op)).is_some() { 0 } else { pipeline_blend::RAW };
        let opaque = blend & pipeline_blend::RAW != 0;
        let blob = CmdWriter::pipeline_blob(
            PipelineDesc {
                color_formats: std::array::from_fn(|i| if outputs & (1 << i) != 0 { color_format } else { 0 }),
                blend,
                outputs,
                shader: id.index,
                instance_stride: instances.defaults.len() as u32,
                ..Default::default()
            },
            &code,
            &bindings,
            &[8, 0, 1, 2],
        );
        Ok(Self {
            id,
            ready: false,
            instances,
            uniforms,
            scope: scope.defaults,
            textures,
            opaque,
            blob,
        })
    }

    pub fn create(&self, writer: &mut CmdWriter, dialect: u32) {
        writer.pipeline_create(self.id, dialect, Attr::default(), &self.blob);
    }

    /// One draw of a single non-instanced quad (`Inst::none(1)`).
    pub fn draw_quad(&self, writer: &mut CmdWriter, uniforms: &[f32], textures: &[Id], scissor: [f32; 4]) {
        let tex = self.bind(writer, textures);
        let uniforms = [Default::default(), Default::default(), writer.put_uniform(uniforms), writer.put_uniform(&self.scope)];
        writer.draw(Draw {
            pipeline: self.id,
            vb: VERTICES,
            ib: INDICES,
            index: [0, 6],
            inst: Inst::none(1),
            uniforms,
            tex,
            scissor,
            bounds: [f32::NAN; 4],
            flags: if self.opaque { Draw::INDEX_U32 } else { Draw::BLEND | Draw::INDEX_U32 },
            ..Default::default()
        });
    }

    /// One draw of `count` instances of the retained instance buffer `buffer`.
    #[cfg(feature = "desktop")]
    pub fn draw_buffer(&self, writer: &mut CmdWriter, buffer: Id, count: u32, uniforms: &[f32], textures: &[Id], scissor: [f32; 4]) {
        self.draw_range(writer, buffer, 0, count, uniforms, textures, scissor);
    }

    /// One draw of the `count` instances of the retained instance buffer `buffer` from its
    /// `first`.
    pub fn draw_range(&self, writer: &mut CmdWriter, buffer: Id, first: u32, count: u32, uniforms: &[f32], textures: &[Id], scissor: [f32; 4]) {
        if count == 0 {
            return;
        }
        let tex = self.bind(writer, textures);
        let uniforms = [Default::default(), Default::default(), writer.put_uniform(uniforms), writer.put_uniform(&self.scope)];
        writer.draw(Draw {
            pipeline: self.id,
            vb: VERTICES,
            ib: INDICES,
            index: [0, 6],
            inst: Inst::buffer(buffer, first, count),
            uniforms,
            tex,
            scissor,
            bounds: [f32::NAN; 4],
            flags: if self.opaque { Draw::INDEX_U32 } else { Draw::BLEND | Draw::INDEX_U32 },
            ..Default::default()
        });
    }

    pub fn draw(
        &self,
        writer: &mut CmdWriter,
        buffer: &mut InstanceBuffer,
        data: &[f32],
        uniforms: &[f32],
        textures: &[Id],
        scissor: [f32; 4],
    ) {
        let count = buffer.write(writer, data, self.instances.defaults.len());
        self.draw_range(writer, buffer.id, 0, count, uniforms, textures, scissor);
    }

    /// The draw's texture ids, one for each texture the shader declares, in its order.
    fn bind(&self, writer: &mut CmdWriter, textures: &[Id]) -> makepad_hal::Range {
        debug_assert_eq!(textures.len(), self.textures.len(), "a boot draw binds one id per declared texture");
        if self.textures.is_empty() {
            Default::default()
        } else {
            writer.put_ids(&textures[..self.textures.len()])
        }
    }
}
