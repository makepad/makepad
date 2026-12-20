//! VideoCore VII renderer. A single worker owns the GPU address space. The
//! queue orders upload, draw, readback and retirement across HAL sessions.
//! The boot display stays on its firmware scanout (BCM2712 SoC card §2.8).
use makepad_hal::buffers::{self, CmdView, PipelineBlob};
use makepad_hal::direct::{normalize_modes, single_screen_snapshot, LinuxDisplayOutput, LinuxDisplaySnapshot};
#[cfg(target_os = "linux")]
use makepad_hal::direct::{match_mode_rate, parse_mode_string, DisplayCommand, DisplayPacing};
use makepad_hal::exec::{self, Gpu, LentState, PipeStatus, SubmittedFrame};
use makepad_hal::lease::Lease;
use makepad_hal::ledger::Kind;
use makepad_hal::session::{BufferObj, Session, TextureObj, World, HOST};
use makepad_hal::types::*;
use makepad_hal::{Backend, BackendCtx, FastMap, Hal, Pixels, SessionNotify};
use makepad_os_core::abi::{KernelPalTable, PixelFormat, DMA_FLAG_CACHE_WC, VA_MMIO_BASE};
use makepad_os_v3d as v3d;
use v3d::cl::{Blend, CfgBits, TileBuffer, VaryingFlags};
use v3d::desc::{Attribute, Sampler, ShaderState, Texture,
    TmuConfigParam0, TmuConfigParam1};
use v3d::enums::*;
use v3d::job::{self, Color, Depth, Encoder};
use v3d::tiling::UifLayout;
use v3d::{Buffer, Device, Dma, Error, V3dMmio, V3dPhysAlloc};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Instant;

const ALIGN: u32 = 16;
type Key = (u32, Id);
/// The firmware framebuffer's bus token in saved display profiles.
const DISPLAY_BUS: &str = "soc:bcm2712-disp";
/// Why the inventory refuses a mode other than the one the firmware set.
const NO_MODESET: &str = "the firmware framebuffer keeps the mode the firmware set";

/// The compiler resolves IO indices to HAL binding slots and supplies
/// validated code and ordered QPU uniform streams. Never execute client bytes.
pub trait V3dShaderCompiler: Send + Sync {
    fn dialect(&self) -> u32;
    fn compile(&self, blob: &PipelineBlob<'_>) -> Result<Program, String>;
}

#[derive(Clone, Copy, Debug)]
pub enum Uniform {
    /// Block 0 = pass, 1..4 = draw/list/dynamic/scope, 5..8 = persistent buffers.
    Word { block: u8, word: u32 },
    ScaleX, ScaleY, ScaleZ, OffsetZ,
    Constant(u32),
    Texture(usize),
    Sampler(usize),
    Size { slot: usize, axis: u8 },
}

#[derive(Default)]
pub struct Stage {
    pub code: Vec<u64>,
    pub uniforms: Vec<Uniform>,
}

#[derive(Default)]
pub struct Program {
    pub cs: Stage,
    pub vs: Stage,
    pub fs: Stage,
    /// Code and uniform addresses are filled when resources become resident.
    pub state: ShaderState,
    /// Addresses are byte offsets, divisor zero selects geometry, one selects instances.
    pub attributes: Vec<Attribute>,
    /// HAL binding slot and sampler, in compiler texture order.
    pub samplers: Vec<(usize, Sampler)>,
    pub flat_mask: u128,
}

struct Pipeline {
    code: Buffer,
    program: Program,
    blend: u32,
}

#[derive(Clone, Copy)]
struct Format {
    hal: u32,
    cpp: usize,
    output: OutputImageFormat,
    texture: TextureDataFormat,
    bpp: InternalBpp,
    clamp: RenderTargetTypeClamp,
}

impl Format {
    fn new(hal: u32) -> Option<Self> {
        use OutputImageFormat as O;
        use TextureDataFormat as T;
        use InternalBpp::*;
        use RenderTargetTypeClamp::*;
        let (cpp, output, texture, bpp, clamp) = match hal {
            format::RGBA8 | format::BGRA8 => (4,O::Rgba8,T::Rgba8,Bpp32,Unorm8),
            format::R8 => (1,O::R8,T::R8,Bpp32,Unorm8),
            format::RG8 => (2,O::Rg8,T::Rg8,Bpp32,Unorm8),
            format::RGBA16F => (8,O::Rgba16f,T::Rgba16f,Bpp64,Float16),
            format::RGBA32F => (16,O::Rgba32f,T::Rgba32f,Bpp128,Float32),
            format::DEPTH32F => (4,O::D32f,T::DepthComp32f,Bpp32,Float32),
            format::DEPTH24_STENCIL8 => (4,O::D24s8,T::Depth24X8,Bpp32,Unorm8),
            _ => return None,
        };
        Some(Self { hal, cpp, output, texture, bpp, clamp })
    }

    fn clear(self, rgba: [f32; 4]) -> [u32; 4] {
        match self.bpp {
            InternalBpp::Bpp32 => {
                let v = rgba.map(|x| (x.clamp(0., 1.) * 255.).round() as u8);
                [u32::from_le_bytes(v), 0, 0, 0]
            }
            InternalBpp::Bpp64 => {
                let [r,g,b,a] = rgba.map(|x| u32::from(half(x)));
                [r | g << 16, b | a << 16, 0, 0]
            }
            InternalBpp::Bpp128 => rgba.map(f32::to_bits),
        }
    }
}

// Round to nearest, ties to even, including at the subnormal boundary.
fn half(x: f32) -> u16 {
    let v = x.to_bits();
    let sign = (v >> 16) as u16 & 0x8000;
    let exp = ((v >> 23) & 255) as i32 - 127;
    if exp > 15 { return sign | if x.is_nan() { 0x7e00 } else { 0x7c00 }; }
    if exp < -25 { return sign; }
    let shift = 13 + (-14 - exp).max(0);
    let mantissa = (v & 0x7fffff) | 0x800000;
    let rounded = (mantissa + (1 << (shift - 1)) - 1 + ((mantissa >> shift) & 1)) >> shift;
    sign | (((exp + 14).max(0) as u16) << 10) + rounded as u16
}

#[derive(Clone, Copy)]
struct Image {
    buf: Buffer,
    format: Format,
    size: [u16; 2],
    tiled: Option<UifLayout>,
}

impl Image {
    fn surface(self) -> TileBuffer {
        let [w,h] = self.size;
        TileBuffer {
            address: self.buf.va(), height: h,
            memory: self.tiled.map_or(MemoryFormat::Raster, |u| u.memory_format()),
            stride: self.tiled.map_or((w as u32 * 4).next_multiple_of(64), |u| u.height_in_ub()),
            format: self.format.output, swap_rb: self.format.hal == format::BGRA8,
            ..Default::default()
        }
    }

    fn texture(self) -> v3d::Result<Texture> {
        let layout = self.tiled.ok_or(Error::InvalidField)?;
        let mut tex = Texture {
            address: self.buf.va(), width: self.size[0], height: self.size[1],
            format: self.format.texture, rb_swap: self.format.hal == format::BGRA8,
            ub_pad: layout.ub_pad(), ..Default::default()
        };
        use Swizzle::*;
        if self.format.cpp == 1 { tex.swizzle = [Red,Zero,Zero,One]; }
        if self.format.cpp == 2 { tex.swizzle = [Red,Green,Zero,One]; }
        Ok(tex)
    }

    fn read(self, src: &[u8], rect: [u32; 4]) -> Option<(u32, Vec<u8>)> {
        let [x,y,w,h] = rect;
        if w == 0 || h == 0 || x.checked_add(w)? > self.size[0] as u32
            || y.checked_add(h)? > self.size[1] as u32 { return None; }
        let pitch = w as usize * self.format.cpp;
        let mut out = vec![0; pitch * h as usize];
        if let Some(layout) = self.tiled {
            layout.download(src, rect, &mut out, pitch).ok()?;
        } else {
            let stride = self.surface().stride as usize;
            for (row, dst) in out.chunks_exact_mut(pitch).enumerate() {
                let start = (y as usize + row) * stride + x as usize * 4;
                dst.copy_from_slice(src.get(start..start + pitch)?);
            }
        }
        if self.format.hal == format::BGRA8 {
            for px in out.chunks_exact_mut(4) { px.swap(0,2); }
        }
        let rgba = matches!(self.format.hal, format::RGBA8 | format::BGRA8);
        Some((if rgba { readback::OK } else { readback::NATIVE }, out))
    }
}

#[derive(Default)]
struct Resources {
    textures: FastMap<Key, Image>,
    buffers: FastMap<Key, Buffer>,
    pipes: FastMap<Key, Pipeline>,
    windows: FastMap<Key, Swapchain>,
}

#[derive(Default)]
struct Swapchain {
    front: Option<Image>,
    spare: Option<Image>,
}

impl Swapchain {
    fn acquire<M: V3dMmio, A: V3dPhysAlloc>(&mut self, dev: &mut Device<M,A>,
        size: [u16; 2], load: bool) -> v3d::Result<Image>
    {
        if self.front.or(self.spare).is_some_and(|im| im.size != size) {
            self.release(dev)?;
        }
        if load {
            if let Some(image) = self.front { return Ok(image); }
        }
        if let Some(im) = self.spare { return Ok(im); }
        let pitch = (size[0] as usize * 4).next_multiple_of(64);
        let bytes = pitch * size[1] as usize;
        let buf = match dev.allocate(bytes, true) {
            Err(Error::OutOfMemory) if self.front.is_some() => return Ok(self.front.unwrap()),
            result => result?,
        };
        let image = Image { buf, format: Format::new(format::RGBA8).unwrap(), size, tiled: None };
        self.spare = Some(image);
        Ok(image)
    }

    fn present(&mut self, image: Image) {
        if self.front.is_none_or(|old| old.buf != image.buf) {
            self.spare = self.front.replace(image);
        }
    }

    fn release<M: V3dMmio, A: V3dPhysAlloc>(&mut self, dev: &mut Device<M,A>) -> v3d::Result<()> {
        for im in [self.front.take(), self.spare.take()].into_iter().flatten() {
            dev.free(im.buf)?;
        }
        Ok(())
    }
}

struct BatchDraw {
    draw: Draw,
    textures: Vec<Option<Key>>,
    runs: Vec<[u32; 2]>,
}

struct BatchPass {
    pass: Pass,
    colors: Vec<ColorSlot>,
    views: Vec<exec::PassView>,
    draws: Vec<BatchDraw>,
}

struct Frame {
    key: Key,
    kind: u32,
    number: u64,
    window_size: [u16; 2],
    passes: Vec<BatchPass>,
    stream: Vec<u8>,
}

fn clip(vp: [f32; 4], scissor: [f32; 4], size: [u16; 2]) -> Option<[u16; 4]> {
    let [x,y,w,h] = vp;
    let [a,b,c,d] = if scissor.iter().all(|v| v.is_finite()) { scissor } else { [0.,0.,w,h] };
    if c <= 0. || d <= 0. { return None; }
    let left = (x + a.max(0.)).floor().max(0.) as u16;
    let top = (y + b.max(0.)).floor().max(0.) as u16;
    let right = ((x + (a+c).min(w)).ceil() as u16).min(size[0]);
    let bottom = ((y + (b+d).min(h)).ceil() as u16).min(size[1]);
    if left >= right || top >= bottom { return None; }
    Some([left, top, right-left, bottom-top])
}

struct Inputs<'a> {
    blocks: [&'a [u8]; 9],
    textures: Vec<[u32; 4]>,
    vp: [f32; 4],
}

impl Inputs<'_> {
    fn pack(&self, stage: &Stage) -> v3d::Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(stage.uniforms.len() * 4);
        for &source in &stage.uniforms {
            let value = match source {
                Uniform::Word { block, word } => {
                    let offset = word as usize * 4;
                    let data = self.blocks.get(block as usize)
                        .and_then(|b| b.get(offset..offset+4)).ok_or(Error::InvalidField)?;
                    u32::from_le_bytes(data.try_into().unwrap())
                }
                Uniform::ScaleX => (self.vp[2] * 8.).to_bits(),
                Uniform::ScaleY => (-self.vp[3] * 8.).to_bits(),
                Uniform::ScaleZ | Uniform::OffsetZ => 0.5f32.to_bits(),
                Uniform::Constant(v) => v,
                Uniform::Texture(i) => self.textures.get(i).ok_or(Error::InvalidField)?[0],
                Uniform::Sampler(i) => self.textures.get(i).ok_or(Error::InvalidField)?[1],
                Uniform::Size { slot, axis: axis @ 0..=1 } =>
                    self.textures.get(slot).ok_or(Error::InvalidField)?[2 + axis as usize],
                _ => return Err(Error::InvalidField),
            };
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        Ok(bytes)
    }
}

impl Resources {
    fn draw<A: V3dPhysAlloc>(&self, enc: &mut Encoder<'_, A>, frame: &Frame,
        pass: &job::Pass<'_>, view: &exec::PassView, item: &BatchDraw) -> v3d::Result<()>
    {
        let sid = frame.key.0;
        let d = &item.draw;
        let Some(pipe) = self.pipes.get(&(sid,d.pipeline)) else { return Ok(()) };
        let program = &pipe.program;
        let mut vp = view.rect;
        if vp[2] <= 0. || vp[3] <= 0. {
            vp = [0.,0.,pass.size[0] as f32,pass.size[1] as f32];
        }
        let Some(scissor) = clip(vp, d.scissor, pass.size) else { return Ok(()) };
        let [first,count] = d.index;
        if count == 0 { return Ok(()); }
        let buffer = |id| self.buffers.get(&(sid,id)).copied().ok_or(Error::InvalidField);
        let mut textures = Vec::with_capacity(program.samplers.len());
        for &(i, sampler) in &program.samplers {
            let tex = if let Some(&Some(key)) = item.textures.get(i) {
                self.textures.get(&key).ok_or(Error::InvalidField)?.texture()?
            } else {
                Texture { address: enc.upload(&[0; 1024], 64)?, width: 1, height: 1, ..Default::default() }
            };
            let state = enc.upload(&tex.encode(enc.identity.iprev)?.0, 16)?;
            let samp = enc.upload(&sampler.encode()?.0, 8)?;
            textures.push([
                TmuConfigParam0::new(state, 4)?.0,
                TmuConfigParam1::new(samp, true, false, false)?.0,
                (tex.width as f32).to_bits(), (tex.height as f32).to_bits(),
            ]);
        }
        let mut blocks: [&[u8]; 9] = [&[]; 9];
        for (slot, range) in std::iter::once(view.uniforms).chain(d.uniforms).enumerate() {
            blocks[slot] = exec::uniform_slice(&frame.stream, range, ALIGN).ok_or(Error::InvalidField)?;
        }
        for (i,id) in d.ubufs.into_iter().enumerate() {
            if !id.is_none() { blocks[5+i] = enc.bytes(buffer(id)?)?; }
        }
        let inputs = Inputs { vp, blocks, textures };
        let streams = [inputs.pack(&program.cs)?, inputs.pack(&program.vs)?, inputs.pack(&program.fs)?];
        let mut shader = program.state;
        for (stage, stream) in [&mut shader.cs,&mut shader.vs,&mut shader.fs].into_iter().zip(streams) {
            if !stream.is_empty() { stage.uniforms = enc.upload(&stream, 4)?; }
        }
        let mut attrs = program.attributes.clone();
        let indexed = !d.ib.is_none() && d.flags & Draw::NON_INDEXED == 0;
        for a in &mut attrs {
            let buf = buffer(if a.divisor == 0 { d.vb } else { d.inst.id })?;
            let stride = a.stride as usize;
            if stride == 0 || a.address as usize + a.components as usize * 4 > stride
                || buf.size() < stride { return Err(Error::InvalidField); }
            a.max_index = (buf.size() / stride - 1) as u32;
            a.address = a.address.checked_add(buf.va()).ok_or(Error::InvalidField)?;
            if a.divisor == 0 && !indexed && first as u64 + count as u64 > a.max_index as u64 + 1 {
                return Err(Error::InvalidField);
            }
        }
        enc.viewport(vp, scissor)?;
        let blend = d.flags & Draw::BLEND != 0 && pipe.blend & pipeline_blend::RAW == 0;
        let depth_test = if pass.depth.is_none() { CompareFunc::Always }
            else if d.flags & Draw::DEPTH_GREATER != 0 { CompareFunc::Greater }
            else { CompareFunc::LessEqual };
        let bcl = &mut enc.bcl;
        bcl.cfg_bits(CfgBits {
            forward: d.flags & Draw::CULL_FRONT == 0, reverse: d.flags & Draw::CULL == 0,
            clockwise: true, depth_test,
            depth_write: pass.depth.is_some() && d.flags & Draw::DEPTH_WRITE != 0,
            depth_offset: d.zbias != 0., blend, wireframe: d.flags & Draw::WIREFRAME != 0,
            z_clip: ZClipMode::MinOneToOne, ..Default::default()
        })?;
        if d.zbias != 0. { bcl.depth_offset(0., d.zbias, 0.); }
        bcl.color_write_masks(0);
        let mask = ((1u16 << pass.colors.len()) - 1) as u8;
        bcl.blend_enables(if blend { mask } else { 0 });
        if blend {
            let mode = if pipe.blend & pipeline_blend::MAX != 0 { BlendMode::Max } else { BlendMode::Add };
            let dst = if pipe.blend & (pipeline_blend::ADD | pipeline_blend::MAX) != 0 {
                BlendFactor::One
            } else { BlendFactor::InvSrcAlpha };
            let equation = Blend { mode, src: BlendFactor::One, dst };
            bcl.blend_cfg(mask, equation, equation);
        }
        bcl.zero_all_flat_shade_flags();
        bcl.zero_all_centroid_flags();
        bcl.zero_all_non_perspective_flags();
        let mut flat = program.flat_mask;
        let mut group = 0;
        while flat != 0 {
            bcl.flat_shade_flags(VaryingFlags { group, lower: VaryingFlagsAction::Unchanged,
                higher: VaryingFlagsAction::Unchanged, mask: flat as u32 & 0x00ff_ffff })?;
            flat >>= 24;
            group += 1;
        }
        enc.shader(shader, &attrs)?;
        let bcl = &mut enc.bcl;
        let ty = if d.flags & Draw::INDEX_U32 != 0 { IndexType::U32 } else { IndexType::U16 };
        if indexed {
            let ib = buffer(d.ib)?;
            if (first as u64 + count as u64) << ty as u8 > ib.size() as u64 {
                return Err(Error::InvalidField);
            }
            bcl.index_buffer_setup(ib.va(), ib.size() as u32);
        }
        let mode = PrimitiveMode::Triangles;
        for &[start,n] in &item.runs {
            if n == 0 { continue; }
            if attrs.iter().any(|a| a.divisor != 0 && start as u64 + n as u64 > a.max_index as u64 + 1) {
                return Err(Error::InvalidField);
            }
            bcl.base_vertex_base_instance(0, start);
            match (indexed, n) {
                (true, 1) => bcl.indexed_prim_list(mode, ty, count, false, first)?,
                (true, _) => bcl.indexed_instanced_prim_list(mode, ty, count, false, n, first)?,
                (false, 1) => bcl.vertex_array_prims(mode, count, first),
                (false, _) => bcl.vertex_array_instanced_prims(mode, count, n, first),
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub struct Display {
    pub pa: u64,
    pub size: [u16; 2],
    pub pitch: u32,
    pub bgra: bool,
}

/// The scanout as the desktop's display menu sees it: one output in the mode it was found in,
/// keyed for saved profiles by its bus token.
struct ScanoutDisplays {
    snapshot: LinuxDisplaySnapshot,
    /// Desktop windows to tell, and requests to answer: (session, request, tag, refusal).
    untold: Vec<(u32, Id)>,
    answers: Vec<(u32, u64, u32, Option<String>)>,
    /// Why a mode other than the shown one is refused.
    no_modeset: &'static str,
}

impl ScanoutDisplays {
    /// `refresh_hz` 0.0: not known, so no mode is listed.
    fn new(name: &str, bus: Option<String>, (width, height, refresh_hz): (u32, u32, f64), no_modeset: &'static str) -> Self {
        let output = LinuxDisplayOutput {
            name: name.into(), width, height, refresh_hz, active: true, status: "active".into(),
            fingerprint: u64::from(width) << 32 | u64::from(height),
            modes: normalize_modes([(width, height, refresh_hz)]), pci: bus, ..Default::default()
        };
        Self { snapshot: single_screen_snapshot(vec![output], None), untold: Vec::new(), answers: Vec::new(), no_modeset }
    }

    /// The window system's part of `cmd`: a desktop window is told the inventory once the
    /// batch is done, a display request is answered then. `false`: the executor handles it.
    fn os(&mut self, sid: u32, cmd: &exec::OsCmd) -> bool {
        match cmd {
            exec::OsCmd::WindowCreate { id, kind, parent, .. }
                if sid != HOST && parent.is_none() && matches!(kind & 0xff, window_kind::NORMAL | window_kind::CHROMELESS) =>
            {
                self.untold.push((sid, *id));
                false
            }
            #[cfg(target_os = "linux")]
            exec::OsCmd::DirectDisplay { req, command } => {
                self.answers.push((sid, *req, u32::from(command.tag()), self.refusal(command)));
                true
            }
            _ => false,
        }
    }

    /// Why `command` cannot be done; `None` when it asks for what is shown already.
    #[cfg(target_os = "linux")]
    fn refusal(&self, command: &DisplayCommand) -> Option<String> {
        let output = &self.snapshot.outputs[0];
        let shown = |mode: &str| parse_mode_string(mode).is_some_and(|(w, h, hz)| {
            (w, h) == (output.width, output.height) && (hz.is_none() || match_mode_rate(&output.modes, w, h, hz).is_some())
        });
        match command {
            DisplayCommand::Mode { name, mode } if *name == output.name => (!mode.as_deref().is_none_or(shown)).then(|| self.no_modeset.into()),
            DisplayCommand::Source(name) if *name == output.name => None,
            DisplayCommand::Pacing(DisplayPacing::Auto) | DisplayCommand::Virtual(None) => None,
            DisplayCommand::Mode { name, .. } | DisplayCommand::Source(name) => Some(format!("there is no output {name}")),
            _ => Some(format!("{} is the only output, in one mode", output.name)),
        }
    }

    /// Delivers what `os` took: the inventory to each new desktop window of a root session,
    /// and the answers.
    fn flush(&mut self, world: &mut World) {
        for (sid, window) in self.untold.drain(..) {
            let Some(s) = world.session_mut(sid).filter(|s| s.parent == HOST) else { continue };
            let inventory = self.snapshot.pack(f64::from(s.dpi));
            s.events.direct_displays(window, 1, &inventory);
        }
        for (sid, req, tag, refusal) in self.answers.drain(..) {
            if let Some(s) = world.session_mut(sid) {
                s.events.direct_display_result(req, tag, refusal.is_none(), refusal.unwrap_or_default().as_bytes());
            }
        }
    }
}

struct Renderer<M: V3dMmio, A: V3dPhysAlloc> {
    dev: Device<M,A>,
    resources: Resources,
    display: Option<(Display, Buffer)>,
    timeout_us: u64,
}

impl<M: V3dMmio, A: V3dPhysAlloc> Renderer<M,A> {
    fn render(&mut self, frame: Frame) -> v3d::Result<bool> {
        let key = frame.key;
        let last = frame.passes.iter().rposition(|p| p.colors.is_empty());
        for (index, batch) in frame.passes.iter().enumerate() {
            let p = &batch.pass;
            let mut colors = Vec::new();
            let mut window = None;
            let mut size = frame.window_size;
            let mut scanout = None;
            if batch.colors.is_empty() {
                let swap = self.resources.windows.entry(key).or_default();
                let load = p.load[0] == pass_load::LOAD;
                let image = swap.acquire(&mut self.dev, size, load)?;
                window = Some(image);
                colors.push(Color::rgba8(image.surface(), (!load).then(|| image.format.clear(p.clear[0])[0])));
                if last == Some(index) && frame.kind & target::OVERLAY == 0 {
                    if let Some((display, fb)) = self.display {
                        if size[0] > display.size[0] || size[1] > display.size[1] { return Err(Error::InvalidField); }
                        scanout = Some(TileBuffer { address: fb.va(), height: size[1],
                            stride: display.pitch, swap_rb: display.bgra, ..Default::default() });
                    }
                }
            } else {
                for slot in &batch.colors {
                    let im = self.resources.textures.get(&(key.0,slot.id)).ok_or(Error::InvalidField)?;
                    if colors.is_empty() { size = im.size; }
                    if im.size != size || format::is_depth(im.format.hal) { return Err(Error::InvalidField); }
                    colors.push(Color { surface: im.surface(), bpp: im.format.bpp, clamp: im.format.clamp,
                        clear: (slot.load != pass_load::LOAD).then(|| im.format.clear(slot.clear)) });
                }
            }
            let depth = if p.depth.is_none() { None } else {
                let im = self.resources.textures.get(&(key.0,p.depth)).ok_or(Error::InvalidField)?;
                let (buffer,ty) = match im.format.hal {
                    format::DEPTH32F => (BufferToStore::Z, InternalDepthType::Depth32f),
                    format::DEPTH24_STENCIL8 => (BufferToStore::ZStencil, InternalDepthType::Depth24),
                    _ => return Err(Error::InvalidField),
                };
                if im.size != size { return Err(Error::InvalidField); }
                Some(Depth { surface: TileBuffer { buffer, ..im.surface() }, ty,
                    clear: (p.load[4] != pass_load::LOAD).then_some((p.clear_depth,p.clear_stencil as u8)) })
            };
            let pass = job::Pass { size, colors: &colors, depth, scanout };
            let resources = &self.resources;
            self.dev.render(&pass, batch.draws.len(), self.timeout_us, |enc| {
                for view in &batch.views {
                    for d in &batch.draws { resources.draw(enc, &frame, &pass, view, d)?; }
                }
                Ok(())
            })?;
            if let Some(im) = window { self.resources.windows.get_mut(&key).unwrap().present(im); }
        }
        Ok(last.is_some())
    }

    fn image(&self, key: Key, window: bool) -> Option<Image> {
        if window { self.resources.windows.get(&key)?.front }
        else { self.resources.textures.get(&key).copied() }
    }

    fn pixels(&self, key: Key, window: bool, rect: Option<[u32; 4]>) -> Option<Readback> {
        let im = self.image(key, window)?;
        let rect = rect.unwrap_or([0,0,im.size[0] as u32,im.size[1] as u32]);
        let (status, data) = im.read(self.dev.bytes(im.buf).ok()?, rect)?;
        Some(Readback { rect, status, data })
    }

    fn remove(&mut self, key: Key, what: Resource) -> v3d::Result<()> {
        let res = &mut self.resources;
        let buf = match what {
            Resource::Texture => res.textures.remove(&key).map(|t| t.buf),
            Resource::Buffer => res.buffers.remove(&key),
            Resource::Pipeline => res.pipes.remove(&key).map(|p| p.code),
            Resource::Window => {
                if let Some(mut swap) = res.windows.remove(&key) { swap.release(&mut self.dev)?; }
                None
            }
        };
        if let Some(buf) = buf { self.dev.free(buf)?; }
        Ok(())
    }
}


#[derive(Clone, Copy)]
enum Resource { Texture, Buffer, Pipeline, Window }

struct Readback {
    rect: [u32; 4],
    status: u32,
    data: Vec<u8>,
}

enum Event {
    Frame { target: Id, kind: u32, frame: u64, elapsed: u64, result: v3d::Result<bool> },
    Read { req: u32, rect: [u32; 4], result: Option<Readback> },
    Buffers { req: u32, leases: Option<Vec<Lease>> },
    Failed(Error),
}

type Work<M,A> = Box<dyn FnOnce(&mut Renderer<M,A>) -> v3d::Result<Option<Event>> + Send>;
struct Batch<M: V3dMmio, A: V3dPhysAlloc> {
    sid: u32,
    epoch: u64,
    work: Work<M,A>,
}

pub struct V3dBackend<M: V3dMmio, A: V3dPhysAlloc> {
    compiler: Arc<dyn V3dShaderCompiler>,
    info: HalInfo,
    allocator: A,
    epochs: FastMap<u32,u64>,
    // Embedded windows are created by World without a texture_create callback.
    embedded: FastMap<Key,Id>,
    generation: u64,
    pending: Vec<Batch<M,A>>,
    send: Option<mpsc::SyncSender<Vec<Batch<M,A>>>>,
    done: mpsc::Receiver<(u32,u64,Event)>,
    worker: Option<JoinHandle<()>>,
    /// The firmware framebuffer, when there is one; its refresh is not known.
    displays: Option<ScanoutDisplays>,
}

impl<M: V3dMmio, A: V3dPhysAlloc> V3dBackend<M,A> {
    fn push(&mut self, sid: u32, work: impl FnOnce(&mut Renderer<M,A>) -> v3d::Result<Option<Event>> + Send + 'static) {
        let epoch = self.epochs.get(&sid).copied().unwrap_or_default();
        self.pending.push(Batch { sid, epoch, work: Box::new(work) });
    }

    fn flush(&mut self) {
        if self.pending.is_empty() { return; }
        let Some(tx) = &self.send else { return };
        match tx.try_send(std::mem::take(&mut self.pending)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(batch)) => self.pending = batch,
            Err(mpsc::TrySendError::Disconnected(_)) => eprintln!("V3D worker stopped"),
        }
    }

    fn collect(&mut self, world: &mut World) {
        self.flush();
        while let Ok((sid,epoch,event)) = self.done.try_recv() {
            if self.epochs.get(&sid).copied().unwrap_or_default() != epoch || world.session(sid).is_none() {
                continue;
            }
            let now = world.now();
            match event {
                Event::Frame { target, kind, frame, elapsed, result } => {
                    match result {
                        Err(e) => {
                            eprintln!("V3D frame {frame} failed: {e:?}");
                            if let Some(s) = world.session_mut(sid) { s.bad(); }
                        }
                        Ok(true) => {
                            world.window_presented(sid,target,frame,elapsed,now);
                            world.to_session(sid, |q| q.frame_ready(target, now));
                        }
                        Ok(false) => {}
                    }
                    world.frame_done(sid,target,kind,frame,elapsed,now,[0.; 2]);
                }
                Event::Read { req, rect, result } => world.to_session(sid, |q| {
                    if let Some(read) = result {
                        q.readback(req,read.status,read.rect,Some(Lease::from_vec(read.data,0)));
                    } else { q.readback(req,readback::FAILED,rect,None); }
                }),
                Event::Buffers { req, leases } => world.to_session(sid, |q| {
                    let status = if leases.is_some() { readback::OK } else { readback::FAILED };
                    q.buffer_leases(req,status,leases.unwrap_or_default());
                }),
                Event::Failed(e) => {
                    eprintln!("V3D resource operation failed: {e:?}");
                    if let Some(s) = world.session_mut(sid) { s.bad(); }
                }
            }
        }
    }

    fn destroy(&mut self, sid: u32, id: Id, what: Resource) {
        self.push(sid, move |r| { r.remove((sid,id), what)?; Ok(None) });
    }

    fn window_image(&self, sid: u32, id: Id) -> (Key,bool) {
        match self.embedded.get(&(sid,id)) {
            Some(&tex) => ((sid,tex),false),
            None => ((sid,id),true),
        }
    }

    fn shutdown(&mut self) {
        if let Some(send) = self.send.take() {
            if !self.pending.is_empty() { let _ = send.send(std::mem::take(&mut self.pending)); }
            drop(send);
        }
        if let Some(thread) = self.worker.take() {
            if thread.join().is_err() { eprintln!("V3D worker panicked"); }
        }
    }

    fn reserve(&mut self, bytes: usize) -> Result<A::Block,String> {
        if !(1..=self.info.max_buffer as usize).contains(&bytes) {
            return Err("invalid V3D allocation size".into());
        }
        let len = bytes.next_multiple_of(v3d::mmu::PAGE);
        let mut block = self.allocator.allocate(len).map_err(|e| format!("V3D DMA: {e:?}"))?;
        if block.bytes().len() < len { return Err("short V3D DMA allocation".into()); }
        v3d::mmu::pte(block.pa(), true).map_err(|e| format!("V3D DMA address: {e:?}"))?;
        block.bytes_mut().fill(0);
        Ok(block)
    }
}

impl<M: V3dMmio, A: V3dPhysAlloc> Drop for V3dBackend<M,A> {
    fn drop(&mut self) { self.shutdown(); }
}

impl<M,A> V3dBackend<M,A>
where M: V3dMmio + Send + 'static, A: V3dPhysAlloc + Send + 'static, A::Block: Send + 'static
{
    /// The allocator shares the device's physical memory domain. No backend
    /// IDs are assumed until the host's dialect and backend tables are wired.
    pub fn from_device(mut dev: Device<M,A>, allocator: A, compiler: Arc<dyn V3dShaderCompiler>,
        backend_id: u32, display: Option<Display>, notify: SessionNotify, timeout_us: u64)
        -> Result<Self,String>
    {
        let scanout = if let Some(d) = display {
            if d.size.contains(&0) || d.pitch < d.size[0] as u32 * 4 || d.pitch >= 1 << 20 {
                return Err("invalid simple framebuffer".into());
            }
            let buf = dev.map_scanout(d.pa, d.pitch as usize * d.size[1] as usize)
                .map_err(|e| format!("V3D scanout: {e:?}"))?;
            Some((d,buf))
        } else { None };
        let mut info = HalInfo {
            backend: backend_id, dialect: compiler.dialect(),
            flags: info_flags::PREFER_SDF_TEXT | if display.is_some() { info_flags::DIRECT_DISPLAY } else { 0 },
            formats: (0..64).filter(|&f| Format::new(f).is_some()).fold(0, |mask,f| mask | (1u64 << f)),
            msaa: 1, dpi: 1., max_texture: 16384,
            max_window: display.map_or([16384; 2], |d| d.size.map(u32::from)),
            max_buffer: ((v3d::mmu::ENTRIES - 1) * v3d::mmu::PAGE) as u64,
            device_kind: device_kind::INTEGRATED, uniform_align: ALIGN, ..Default::default()
        };
        info.set_device_name("Broadcom VideoCore VII V3D 7.1");
        let mut renderer = Renderer { dev, display: scanout, resources: Resources::default(), timeout_us };
        // One batch can wait behind the active batch. The producer retains
        // subsequent work in order and retries on completion, without blocking.
        let (send,recv) = mpsc::sync_channel::<Vec<Batch<M,A>>>(1);
        let (answer,done) = mpsc::channel();
        let worker = std::thread::Builder::new().name("v3d".into()).spawn(move || {
            while let Ok(batch) = recv.recv() {
                let mut wake = None;
                for Batch { sid,epoch,work } in batch {
                    let event = work(&mut renderer).unwrap_or_else(|e| Some(Event::Failed(e)));
                    if let Some(event) = event {
                        // Embedded frames wake the parent even without physical scanout.
                        let window = matches!(event,Event::Frame { kind, .. }
                            if kind & !(target::CAPTURE | target::SNAPSHOT) == target::WINDOW);
                        if answer.send((sid,epoch,event)).is_err() { return; }
                        notify(sid,window);
                        wake = None;
                    } else { wake = Some(sid); }
                }
                if let Some(sid) = wake { notify(sid,false); }
            }
        }).map_err(|e| e.to_string())?;
        let displays = display.map(|d| ScanoutDisplays::new("FB-1", Some(DISPLAY_BUS.into()),
            (u32::from(d.size[0]), u32::from(d.size[1]), 0.0), NO_MODESET));
        Ok(Self {
            compiler, allocator, info, send: Some(send), done, worker: Some(worker),
            epochs: FastMap::default(), embedded: FastMap::default(), generation: 0, pending: Vec::new(), displays,
        })
    }
}

impl<M,A> Gpu for V3dBackend<M,A>
where M: V3dMmio + Send + 'static, A: V3dPhysAlloc + Send + 'static, A::Block: Send + 'static
{
    fn texture_create(&mut self, s: &mut Session, id: Id, t: &mut TextureObj) -> Result<(),String> {
        let format = Format::new(t.format).ok_or("unsupported V3D format")?;
        if t.w.max(t.h) > self.info.max_texture || t.mips > 1 || t.depth > 1 || t.is_volume() {
            return Err("V3D expects a single 2D image".into());
        }
        let layout = UifLayout::new(t.w,t.h,format.cpp,false).map_err(|e| format!("UIF: {e:?}"))?;
        let block = self.reserve(layout.size())?;
        t.bytes = block.bytes().len() as u64;
        let key = (s.id,id);
        let size = [t.w as u16,t.h as u16];
        self.push(s.id, move |r| {
            r.remove(key, Resource::Texture)?;
            let buf = r.dev.import(block, layout.size(), true)?;
            r.resources.textures.insert(key, Image { buf, format, size, tiled: Some(layout) });
            Ok(None)
        });
        Ok(())
    }

    fn texture_update(&mut self, s: &mut Session, id: Id, _: &TextureObj, mip: u16,
        rect: [u32; 4], layer: u32, data: &[u8])
    {
        if mip != 0 || layer != 0 { s.bad(); return; }
        let key = (s.id,id);
        let data = data.to_vec();
        self.push(s.id, move |r| {
            let im = r.resources.textures.get(&key).ok_or(Error::InvalidField)?;
            let layout = im.tiled.ok_or(Error::InvalidField)?;
            layout.upload(r.dev.bytes_mut(im.buf)?, rect, &data, rect[2] as usize * layout.cpp())?;
            Ok(None)
        });
    }

    fn texture_destroy(&mut self, sid: u32, id: Id) { self.destroy(sid,id,Resource::Texture); }

    fn texture_copy(&mut self, s: &mut Session, src: Id, dst: Id, params: &TextureCopyParams) {
        let sid = s.id;
        let p = *params;
        let [w,h,d] = p.extent;
        let [x,y,z] = p.src_origin;
        let [u,v,t] = p.dst_origin;
        if d != 1 || z | t | p.src_mip | p.dst_mip | p.src_layer | p.dst_layer != 0 { s.bad(); return; }
        self.push(sid, move |r| {
            let a = r.resources.textures.get(&(sid,src)).ok_or(Error::InvalidField)?;
            let b = r.resources.textures.get(&(sid,dst)).ok_or(Error::InvalidField)?;
            let from = a.tiled.ok_or(Error::InvalidField)?;
            let to = b.tiled.ok_or(Error::InvalidField)?;
            if from.cpp() != to.cpp() || w > from.width() || h > from.height() { return Err(Error::InvalidField); }
            // Copy complete rows in memmove order, including overlapping atlas moves.
            let pitch = w as usize * from.cpp();
            let mut row = vec![0;pitch];
            for i in 0..h {
                let dy = if src == dst && v > y { h - 1 - i } else { i };
                from.download(r.dev.bytes(a.buf)?,[x,y.saturating_add(dy),w,1],&mut row,pitch)?;
                to.upload(r.dev.bytes_mut(b.buf)?,[u,v.saturating_add(dy),w,1],&row,pitch)?;
            }
            Ok(None)
        });
    }

    fn texture_readback(&mut self, s: &mut Session, id: Id, req: u32, rect: [u32; 4]) {
        let key = match exec::lent_state(s,s.id,id) {
            LentState::Lent(l) => (l.child,l.tex),
            LentState::Own => (s.id,id),
            LentState::Dead => { s.events.readback(req,readback::FAILED,rect,None); return; }
        };
        self.push(s.id, move |r| Ok(Some(Event::Read { req, rect, result: r.pixels(key,false,Some(rect)) })));
    }

    // Cross-session sampling uses HAL lent references. No raw address is a share handle.
    fn texture_share(&mut self, s: &mut Session, id: Id) { s.events.texture_shared(id,0); }
    fn texture_import(&mut self, _: &mut Session, _: Id, _: u64, _: u32) -> Option<TextureObj> { None }

    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(),String> {
        let size = usize::try_from(b.size).map_err(|_| "invalid V3D buffer size")?;
        let block = self.reserve(size)?;
        b.bytes = block.bytes().len() as u64;
        let writable = b.kind & buffer_kind::KIND_MASK == buffer_kind::STORAGE;
        let key = (s.id,id);
        self.push(s.id, move |r| {
            r.remove(key, Resource::Buffer)?;
            let buf = r.dev.import(block, size, writable)?;
            r.resources.buffers.insert(key,buf);
            Ok(None)
        });
        Ok(())
    }

    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, _: &mut BufferObj, parts: BufferParts<'_>) {
        let key = (s.id,id);
        // SAFETY: HAL guarantees these bytes for the duration of this submit.
        let pieces: Vec<_> = unsafe { parts.iter() }.map(|(off,b)| (off as usize,b.to_vec())).collect();
        self.push(s.id, move |r| {
            let buf = *r.resources.buffers.get(&key).ok_or(Error::InvalidField)?;
            let dst = r.dev.bytes_mut(buf)?;
            for (off,bytes) in pieces {
                dst.get_mut(off..off.saturating_add(bytes.len())).ok_or(Error::InvalidField)?.copy_from_slice(&bytes);
            }
            Ok(None)
        });
    }

    fn buffer_destroy(&mut self, sid: u32, id: Id) { self.destroy(sid,id,Resource::Buffer); }
    fn buffer_evictable(&mut self, _: u32, _: Id) {}

    fn buffer_copy(&mut self, s: &mut Session, src: Id, dst: Id, src_off: u64, dst_off: u64, len: u64) {
        let sid = s.id;
        self.push(sid,move |r| {
            let a = *r.resources.buffers.get(&(sid,src)).ok_or(Error::InvalidField)?;
            let b = *r.resources.buffers.get(&(sid,dst)).ok_or(Error::InvalidField)?;
            let [x,y,n] = [src_off,dst_off,len].map(|v| v as usize);
            if x.saturating_add(n) > a.size() || y.saturating_add(n) > b.size() { return Err(Error::InvalidField); }
            if a == b {
                r.dev.bytes_mut(a)?.copy_within(x..x+n,y);
            } else {
                let mut page = [0;v3d::mmu::PAGE];
                for off in (0..n).step_by(page.len()) {
                    let bytes = (n-off).min(page.len());
                    page[..bytes].copy_from_slice(&r.dev.bytes(a)?[x+off..x+off+bytes]);
                    r.dev.bytes_mut(b)?[y+off..y+off+bytes].copy_from_slice(&page[..bytes]);
                }
            }
            Ok(None)
        });
    }

    fn buffer_clear(&mut self, s: &mut Session, id: Id, off: u64, len: u64) {
        let key = (s.id,id);
        self.push(s.id,move |r| {
            let buf = *r.resources.buffers.get(&key).ok_or(Error::InvalidField)?;
            r.dev.bytes_mut(buf)?.get_mut(off as usize..off.saturating_add(len) as usize)
                .ok_or(Error::InvalidField)?.fill(0);
            Ok(None)
        });
    }

    fn buffer_readbacks(&mut self, s: &mut Session, req: u32, ranges: &[BufferReadRange]) {
        let sid = s.id;
        let ranges = ranges.to_vec();
        self.push(sid,move |r| {
            let leases = ranges.iter().enumerate().map(|(i,range)| {
                let buf = *r.resources.buffers.get(&(sid,range.id))?;
                let end = range.offset.checked_add(range.len)? as usize;
                let src = r.dev.bytes(buf).ok()?.get(range.offset as usize..end)?;
                let mut out = Vec::new();
                out.try_reserve_exact(src.len()).ok()?;
                out.extend_from_slice(src);
                Some(Lease::from_vec(out,i as u32))
            }).collect();
            Ok(Some(Event::Buffers { req, leases }))
        });
    }

    fn pipeline_create(&mut self, s: &mut Session, id: Id, dialect: u32, blob: &PipelineBlob, _: Attr) -> PipeStatus {
        if dialect != self.info.dialect { return PipeStatus::Unsupported("unexpected V3D shader dialect"); }
        let mut p = match self.compiler.compile(blob) {
            Ok(p) => p,
            Err(e) => return PipeStatus::Failed(e),
        };
        if p.attributes.len() > 31 || p.attributes.iter().any(|a| a.encode().is_err())
            || p.samplers.iter().any(|(_,s)| s.encode().is_err())
            || [&p.cs,&p.vs,&p.fs].iter().any(|s| s.code.is_empty())
        {
            return PipeStatus::Failed("invalid V3D program reflection".into());
        }
        let size = (p.cs.code.len() + p.vs.code.len() + p.fs.code.len()) * 8;
        let mut block = match self.reserve(size) {
            Ok(b) => b, Err(e) => return PipeStatus::Failed(e),
        };
        let mut offset = 0;
        for (stage, state) in [(&mut p.cs,&mut p.state.cs),(&mut p.vs,&mut p.state.vs),(&mut p.fs,&mut p.state.fs)] {
            state.code = offset as u32;
            for word in std::mem::take(&mut stage.code) {
                block.bytes_mut()[offset..offset+8].copy_from_slice(&word.to_le_bytes());
                offset += 8;
            }
        }
        let key = (s.id,id);
        let blend = blob.desc.blend;
        self.push(s.id, move |r| {
            r.remove(key, Resource::Pipeline)?;
            let code = r.dev.import(block,size,false)?;
            for stage in [&mut p.state.cs,&mut p.state.vs,&mut p.state.fs] { stage.code += code.va(); }
            r.resources.pipes.insert(key, Pipeline { code, program: p, blend });
            Ok(None)
        });
        PipeStatus::Ready
    }

    fn pipeline_destroy(&mut self, sid: u32, id: Id) -> bool {
        self.destroy(sid,id,Resource::Pipeline);
        false
    }


    fn frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32,
        packet: u32, view: &CmdView, now: u64) -> Option<SubmittedFrame>
    {
        let pkt = view.frames.get(packet as usize)?;
        let stream = exec::packet_uniforms(view,pkt)?;
        let start = pkt.passes.off as usize;
        let passes = view.passes.get(start..start.checked_add(pkt.passes.len as usize)?)?;
        let mut prepared = Vec::with_capacity(passes.len());
        let mut deps = Vec::new();
        let mut window = false;
        let win = s.windows.get(sid,target).ok();
        let embedded = win.and_then(|w| w.val.embedded.map(|em| em.tex));
        let mut extent = win.map(|w| {
            let points = [w.val.geom[2],w.val.geom[3]].map(f64::from);
            makepad_hal::window_pixels(points,s.window_dpi(target) as f64).map(|n| n as f32)
        });
        let mut total = 0;
        for &pass in passes {
            if pass.kind != pass_kind::DRAW || pass.views > 1 || pass.samples > 1
                || !buffers::pass_colors_valid(view.arena,&pass) || pass.depth_layer != 0 || pass.depth_mip != 0
            { return None; }
            let mut views = Vec::new();
            exec::pass_views_into(&pass,view.arena,stream,ALIGN,&mut views).ok()?;
            let mut colors = buffers::pass_colors(view.arena,&pass).to_vec();
            while colors.last().is_some_and(|c| c.id.is_none()) { colors.pop(); }
            if colors.is_empty() {
                if kind & !target::FLAGS != target::WINDOW { return None; }
                window = true;
                extent.get_or_insert([pass.viewport[2],pass.viewport[3]]);
                if let Some(tex) = embedded {
                    if self.embedded.get(&(sid,target)) != Some(&tex) {
                        let mut obj = s.textures.get(sid,tex).ok()?.val.clone();
                        self.texture_create(s,tex,&mut obj).ok()?;
                        if let Some(old) = self.embedded.insert((sid,target),tex) {
                            self.texture_destroy(sid,old);
                        }
                    }
                    colors.push(ColorSlot { id: tex, load: pass.load[0], clear: pass.clear[0],
                        layer: 0, mip: 0 });
                } else if s.parent != 0 { return None; }
            }
            for c in &colors {
                if c.id.is_none() || c.layer != 0 || c.mip != 0 { return None; }
                s.ledger.touch(Kind::Texture,c.id.index,c.id.gen,pkt.frame,now);
            }
            if !pass.depth.is_none() {
                s.ledger.touch(Kind::Texture,pass.depth.index,pass.depth.gen,pkt.frame,now);
            }
            let start = pass.draws.off as usize;
            let source = view.draws.get(start..start.checked_add(pass.draws.len as usize)?)?;
            let mut draws = Vec::with_capacity(source.len());
            for &draw in source {
                if Draw::cull_mode(draw.flags).is_none() { return None; }
                for range in draw.uniforms { exec::uniform_slice(stream,range,ALIGN)?; }
                s.ledger.touch(Kind::Pipeline,draw.pipeline.index,draw.pipeline.gen,pkt.frame,now);
                for id in [draw.vb,draw.ib,draw.inst.id].into_iter().chain(draw.ubufs) {
                    if !id.is_none() { s.ledger.touch(Kind::Buffer,id.index,id.gen,pkt.frame,now); }
                }
                let runs = if draw.inst_ranges.len == 0 { vec![[draw.inst.off,draw.inst.count]] }
                    else { buffers::read_pairs(view.arena,draw.inst_ranges).collect() };
                if draw.inst_ranges.len != 0 && runs.len() != draw.inst_ranges.len as usize { return None; }
                let mut textures = Vec::new();
                for [index,gen] in buffers::read_pairs(view.arena,draw.tex) {
                    let id = Id::new(index,gen);
                    textures.push(match exec::lent_state(s,sid,id) {
                        LentState::Lent(l) => { deps.push(l); Some((l.child,l.tex)) }
                        LentState::Own if !id.is_none() => {
                            s.ledger.touch(Kind::Texture,id.index,id.gen,pkt.frame,now);
                            Some((sid,id))
                        }
                        _ => None,
                    });
                }
                if textures.len() != draw.tex.len as usize { return None; }
                draws.push(BatchDraw { draw, textures, runs });
                total += 1;
            }
            prepared.push(BatchPass { pass, colors, views, draws });
        }
        let limits = self.info.max_window;
        let extent = extent.unwrap_or([0.;2]);
        let window_size = std::array::from_fn(|i| {
            let n = extent[i].ceil() as u32;
            (if n == 0 { limits[i] } else { n.min(limits[i]) }) as u16
        });
        let frame = Frame { key: (sid,target), kind, number: pkt.frame, passes: prepared,
            stream: stream.to_vec(), window_size };
        s.frame = frame.number;
        s.stats.draws += total;
        s.stats.frames += 1;
        self.push(sid,move |r| {
            let number = frame.number;
            let start = Instant::now();
            let result = r.render(frame);
            Ok(Some(Event::Frame { target,kind,frame: number,result,elapsed: start.elapsed().as_nanos() as u64 }))
        });
        Some(SubmittedFrame { deps,window })
    }

    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32) {
        let (key,swap) = self.window_image(s.id,window);
        self.push(s.id, move |r| Ok(Some(Event::Read { req, rect: [0;4], result: r.pixels(key,swap,None) })));
    }

    fn window_closed(&mut self, sid: u32, id: Id) {
        if let Some(tex) = self.embedded.remove(&(sid,id)) { self.texture_destroy(sid,tex); }
        else { self.destroy(sid,id,Resource::Window); }
    }

    fn os(&mut self, sid: u32, cmd: exec::OsCmd) -> bool {
        self.displays.as_mut().is_some_and(|d| d.os(sid,&cmd))
    }
}

impl<M,A> Backend for V3dBackend<M,A>
where M: V3dMmio + Send + 'static, A: V3dPhysAlloc + Send + 'static, A::Block: Send + 'static
{
    fn info(&self) -> HalInfo { self.info }

    fn submit(&mut self, world: &mut World, sid: u32, view: &CmdView) {
        self.collect(world);
        exec::submit(self,world,sid,view);
        if let Some(displays) = &mut self.displays { displays.flush(world); }
        self.flush();
    }

    fn step(&mut self, world: &mut World, sid: u32) {
        exec::step_timers(world,sid);
        self.collect(world);
    }

    fn next_due(&self, world: &World, sid: u32) -> Option<u64> {
        exec::next_timer(world,sid)
    }

    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> { Some(self) }

    fn window_pixels(&mut self, world: &mut World, sid: u32, window: Option<Id>) -> Option<Pixels> {
        let id = window.or_else(|| world.session(sid)?.windows.keys_of(sid).into_iter().next())?;
        let (key,swap) = self.window_image(sid,id);
        let (send,recv) = mpsc::sync_channel(1);
        self.push(sid, move |r| {
            let _ = send.send(r.pixels(key,swap,None));
            Ok(None)
        });
        // HAL host automation only. Never called by an application or UI thread.
        self.send.as_ref()?.send(std::mem::take(&mut self.pending)).ok()?;
        let read = recv.recv().ok()??;
        Some(Pixels { w: read.rect[2], h: read.rect[3], rgba: read.data })
    }

    fn session_opened(&mut self, _: &mut World, sid: u32) {
        self.generation += 1;
        self.epochs.insert(sid,self.generation);
    }

    fn session_closed(&mut self, _: &mut World, sid: u32) {
        self.epochs.remove(&sid);
        self.embedded.retain(|k,_| k.0 != sid);
        self.push(sid,move |r| {
            let mut keys = Vec::new();
            let res = &r.resources;
            keys.extend(res.buffers.keys().filter(|k| k.0 == sid).map(|&k| (k,Resource::Buffer)));
            keys.extend(res.textures.keys().filter(|k| k.0 == sid).map(|&k| (k,Resource::Texture)));
            keys.extend(res.pipes.keys().filter(|k| k.0 == sid).map(|&k| (k,Resource::Pipeline)));
            keys.extend(res.windows.keys().filter(|k| k.0 == sid).map(|&k| (k,Resource::Window)));
            for (key,resource) in keys { r.remove(key,resource)?; }
            Ok(None)
        });
        self.flush();
    }

    fn before_exit(&mut self) { self.shutdown(); }
}

#[derive(Clone, Copy)]
struct Pal {
    table: &'static KernelPalTable,
    clock: fn(&KernelPalTable) -> v3d::Result<()>,
}

impl Pal {
    fn address(pa: u64) -> u64 {
        assert!(pa & 3 == 0 && v3d::regs::APERTURES.iter().any(|&(base,len)| (base..base+len).contains(&pa)));
        VA_MMIO_BASE + pa
    }
}

impl V3dMmio for Pal {
    fn read(&mut self, pa: u64) -> u32 {
        // SAFETY: register() requires the verified Device-nGnRnE mapping.
        unsafe { (Self::address(pa) as *const u32).read_volatile() }
    }

    fn write(&mut self, pa: u64, value: u32) {
        // SAFETY: the aperture and word alignment are checked in address().
        unsafe { (Self::address(pa) as *mut u32).write_volatile(value); }
    }

    fn now_us(&self) -> u64 { (self.table.monotonic_ns)() / 1000 }

    fn delay_us(&mut self, us: u32) {
        let start = (self.table.monotonic_ns)();
        while (self.table.monotonic_ns)().wrapping_sub(start) < u64::from(us) * 1000 {
            std::hint::spin_loop();
        }
    }

    fn enable_clock(&mut self) -> v3d::Result<()> { (self.clock)(self.table) }

    fn barrier(&mut self) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: a full data synchronization barrier has no register operands.
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)); }
        #[cfg(not(target_arch = "aarch64"))]
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    }
}

struct PalBlock {
    pal: Pal,
    va: u64,
    pa: u64,
    len: usize,
}

impl Drop for PalBlock {
    fn drop(&mut self) { (self.pal.table.dma_free)(self.va); }
}

impl Dma for PalBlock {
    fn pa(&self) -> u64 { self.pa }
    fn bytes(&self) -> &[u8] {
        // SAFETY: a live PAL allocation, accessed only between GPU jobs.
        unsafe { std::slice::from_raw_parts(self.va as *const u8,self.len) }
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the driver owns this Normal-NC mapping exclusively until drop.
        unsafe { std::slice::from_raw_parts_mut(self.va as *mut u8,self.len) }
    }
}

impl V3dPhysAlloc for Pal {
    type Block = PalBlock;
    fn allocate(&mut self, len: usize) -> v3d::Result<PalBlock> {
        let (mut va,mut pa) = (0,0);
        if (self.table.dma_alloc)(len,DMA_FLAG_CACHE_WC,&mut va,&mut pa) != 0 || va == 0 {
            return Err(Error::OutOfMemory);
        }
        Ok(PalBlock { pal: *self, va, pa, len })
    }
}

/// Register the SoC backend directly with HAL, independently of PCI enumeration.
///
/// # Safety
/// The board must verify the live DT apertures, map them at VA_MMIO_BASE + pa,
/// reserve simple-framebuffer RAM, and provide exclusive GPU and DMA ownership.
pub unsafe fn register(hal: &Hal, table: &'static KernelPalTable, id: u32,
    compiler: Arc<dyn V3dShaderCompiler>, clock: fn(&KernelPalTable) -> v3d::Result<()>, timeout_us: u64)
{
    hal.register_backend(id, Box::new(move |ctx: &BackendCtx| {
        let pal = Pal { table, clock };
        let fb = table.fb;
        let display = if fb.present == 0 { None } else {
            let pitch = fb.stride_pixels.checked_mul(4).ok_or("invalid framebuffer pitch")?;
            if fb.bpp != 32 || fb.phys_base == 0 || fb.size < u64::from(pitch) * u64::from(fb.height) {
                return Err("invalid 32-bit simple framebuffer".into());
            }
            let bgra = match PixelFormat::from_u32(fb.format) {
                PixelFormat::Rgbx8888 => false,
                PixelFormat::Bgrx8888 => true,
                _ => return Err("unsupported framebuffer format".into()),
            };
            Some(Display { pa: fb.phys_base, pitch, bgra,
                size: [fb.width.try_into().map_err(|_| "width")?,fb.height.try_into().map_err(|_| "height")?] })
        };
        let dev = Device::new(pal,pal,false).map_err(|e| format!("V3D init: {e:?}"))?;
        let backend = V3dBackend::from_device(dev,pal,compiler.clone(),id,display,ctx.sessions.clone(),timeout_us)?;
        Ok(Box::new(backend) as Box<dyn Backend>)
    }));
}


/// Bridge from the host compiler's validated V3D container to resident draw state.
pub mod isa {
    use super::*;
    use makepad_os_v3d_isa::{AddressMode, ColorFormat, CompiledV3dProgram, ShaderBinary, UniformSource};
    use v3d::desc::{ShaderFlags, ShaderStage, Vpm};

    pub struct NativeCompiler {
        pub dialect: u32,
        /// Board-verified TLBU encoding for the target index and internal format.
        pub tlbu: fn(u8, ColorFormat) -> Result<u32,String>,
        /// Convert the compiler's input and output word counts to hardware segments.
        pub vpm: fn(u16,u16) -> Result<Vpm,String>,
    }

    fn shader(s: &ShaderBinary) -> ShaderStage {
        ShaderStage { four_way: s.threads == 4, final_section: s.single_seg, ..Default::default() }
    }

    impl NativeCompiler {
        fn stage(&self, binary: ShaderBinary) -> Result<Stage,String> {
            use UniformSource as U;
            let mut uniforms = Vec::with_capacity(binary.uniforms.len());
            for source in binary.uniforms {
                uniforms.push(match source {
                    U::Word { block,word } => Uniform::Word { block,word },
                    U::User { .. } => return Err("unresolved V3D shader IO".into()),
                    U::ViewportScaleX => Uniform::ScaleX,
                    U::ViewportScaleY => Uniform::ScaleY,
                    U::ViewportScaleZ => Uniform::ScaleZ,
                    U::ViewportOffsetZ => Uniform::OffsetZ,
                    U::Texture(i) => Uniform::Texture(i as usize),
                    U::Sampler(i) => Uniform::Sampler(i as usize),
                    U::TextureSize { slot,axis } => Uniform::Size { slot: slot as usize,axis },
                    U::TlbColor { target,format } => Uniform::Constant((self.tlbu)(target,format)?),
                    U::Constant(word) => Uniform::Constant(word),
                });
            }
            Ok(Stage { code: binary.code,uniforms })
        }
    }

    impl V3dShaderCompiler for NativeCompiler {
        fn dialect(&self) -> u32 { self.dialect }

        fn compile(&self, blob: &PipelineBlob<'_>) -> Result<Program,String> {
            let p = CompiledV3dProgram::decode(blob.code)?;
            let state = ShaderState {
                cs: shader(&p.cs), vs: shader(&p.vs), fs: shader(&p.fs),
                cs_vpm: (self.vpm)(p.cs.vpm_input_words,p.cs.vpm_output_words)?,
                vs_vpm: (self.vpm)(p.vs.vpm_input_words,p.vs.vpm_output_words)?,
                varyings: p.varying_count,
                flags: ShaderFlags {
                    clipping: true, point_size: p.point_size, pixel_center_w: true,
                    cs_instance_id: p.cs.reads_instance_id, vs_instance_id: p.vs.reads_instance_id,
                    fs_writes_z: p.writes_z, disable_early_z: p.writes_z || p.uses_discard,
                    ..Default::default()
                },
            };
            let mut samplers = Vec::with_capacity(p.textures.len());
            for (slot,t) in p.textures.iter().enumerate() {
                let Some(s) = t.state else {
                    samplers.push((slot,Sampler::default()));
                    continue;
                };
                let wrap = match s.address {
                    AddressMode::ClampToEdge => WrapMode::Clamp,
                    AddressMode::ClampToZero => WrapMode::Border,
                    AddressMode::Repeat => WrapMode::Repeat,
                    AddressMode::MirroredRepeat => WrapMode::Mirror,
                };
                let filter = if s.linear { FilterMode::Linear } else { FilterMode::Nearest };
                samplers.push((s.binding as usize, Sampler {
                    mag: filter, min: filter, wrap_s: wrap, wrap_t: wrap,
                    anisotropy: s.anisotropy > 1, ..Default::default()
                }));
            }
            let attributes = p.attributes.iter().map(|a| Attribute {
                address: u32::from(a.offset) * 4, components: a.words, divisor: a.instance as u16,
                stride: u32::from(if a.instance { p.instance_words } else { p.geometry_words }) * 4,
                cs_values: a.cs_words, vs_values: a.vs_words, ..Default::default()
            }).collect();
            Ok(Program { state, attributes, samplers, flat_mask: p.flat_shade_mask,
                cs: self.stage(p.cs)?, vs: self.stage(p.vs)?, fs: self.stage(p.fs)? })
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use makepad_hal::buffers::{pack_strs, CmdWriter};
    use makepad_hal::direct::DisplayInventory;
    use makepad_hal::events::HalEvent;
    use v3d::mock::{Allocator, Hardware};

    struct NoShaders;

    impl V3dShaderCompiler for NoShaders {
        fn dialect(&self) -> u32 { 10 }
        fn compile(&self, _: &PipelineBlob<'_>) -> Result<Program,String> { Err("no shaders in this test".into()) }
    }

    /// The firmware framebuffer is the desktop's one output under the SoC's bus token. Its size
    /// is known and its refresh is not: a request for the size is accepted, one for a rate refused.
    #[test]
    fn the_firmware_framebuffer_is_published_under_the_soc_token() {
        let mut world = World::new();
        let sid = world.open(1);
        let dev = Device::new(Hardware::default(),Allocator::default(),false).unwrap();
        let display = Display { pa: 0x4_0000_0000, size: [512,256], pitch: 2048, bgra: true };
        let mut backend = V3dBackend::from_device(dev,Allocator { next_pa: 0x8_0000_0000 },
            Arc::new(NoShaders),10,Some(display),Arc::new(|_,_| {}),1000).unwrap();
        backend.session_opened(&mut world,sid);
        let window = Id::new(1,1);
        let mut cmd = CmdWriter::new(sid);
        cmd.window_create(window,window_kind::NORMAL,Id::NONE,[0.,0.,512.,256.],false);
        for (req,mode) in [(1,"512x256"),(2,"512x256@60"),(3,"1920x1080")] {
            cmd.direct_display_mode(req,&pack_strs(&["FB-1",mode]));
        }
        let buf = cmd.buf();
        // SAFETY: cmd owns all backing arrays until submit returns.
        backend.submit(&mut world,sid,&unsafe { buf.view() }.unwrap());
        let (mut inventories,mut answers) = (Vec::new(),Vec::new());
        world.session_mut(sid).unwrap().events.drain_with(|mut event,payload| {
            event.data.off = 0;
            match event.decode(payload) {
                Some(HalEvent::DirectDisplays { window,inventory,.. }) => inventories.push((window,DisplayInventory::read(inventory).unwrap().snapshot)),
                Some(HalEvent::DirectDisplayResult { req,ok,.. }) => answers.push((req,ok)),
                _ => {}
            }
        });
        let [(told,snapshot)] = inventories.as_slice() else { panic!("one inventory: {inventories:?}") };
        assert_eq!(*told,window);
        let output = &snapshot.outputs[0];
        assert_eq!((output.name.as_str(),output.pci.as_deref(),output.width,output.height,output.refresh_hz),("FB-1",Some(DISPLAY_BUS),512,256,0.));
        assert!(output.modes.is_empty(),"no refresh, so no mode to pick");
        assert_eq!(snapshot.screens.len(),1);
        assert_eq!(answers,[(1,true),(2,false),(3,false)]);
    }
}
