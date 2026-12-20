//! Single-owner CT0 -> CT1 execution. See GPU card §§3, 4.1 and 6.
use alloc::vec::Vec;
use crate::cl::{BlockSize, CommandList, RenderConfig, TileBuffer};
use crate::desc::{Attribute, ShaderState};
use crate::enums::{BufferToStore, InternalBpp, InternalDepthType, PrimitiveMode, RenderTargetTypeClamp};
use crate::mmu::{Memory, PAGE};
use crate::{cache, irq, regs::*, reset, Buffer, Error, Identity, Result, V3dMmio, V3dPhysAlloc};

#[derive(Clone, Copy, Debug)]
pub struct Color {
    pub surface: TileBuffer,
    pub bpp: InternalBpp,
    pub clamp: RenderTargetTypeClamp,
    /// None preserves the attachment.
    pub clear: Option<[u32; 4]>,
}

impl Color {
    pub fn rgba8(surface: TileBuffer, clear: Option<u32>) -> Self {
        Self {
            surface, bpp: InternalBpp::Bpp32, clamp: RenderTargetTypeClamp::Unorm8,
            clear: clear.map(|x| [x, 0, 0, 0]),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Depth {
    pub surface: TileBuffer,
    pub ty: InternalDepthType,
    pub clear: Option<(f32, u8)>,
}

pub struct Pass<'a> {
    pub size: [u16; 2],
    pub colors: &'a [Color],
    pub depth: Option<Depth>,
    /// Optional second store of RT0 into the firmware's live linear framebuffer.
    pub scanout: Option<TileBuffer>,
}

pub fn tile_size(colors: &[Color], msaa4: bool, double: bool) -> Result<[u8; 2]> {
    if !(1..=8).contains(&colors.len()) { return Err(Error::InvalidField); }
    let words: usize = colors.iter().map(|c| 1usize << (c.bpp as u8)).sum();
    let index = words.next_power_of_two().trailing_zeros() + 2 * msaa4 as u32 + double as u32;
    const SIZES: [[u8; 2]; 7] = [[64,64], [64,32], [32,32], [32,16], [16,16], [16,8], [8,8]];
    SIZES.get(index as usize).copied().ok_or(Error::InvalidField)
}

#[derive(Debug)]
pub struct Grid {
    pub tile: [u8; 2],
    pub count: [u16; 2],
    pub tsda: usize,
    pub initial: usize,
    pub overflow: usize,
}

impl Pass<'_> {
    pub fn grid(&self, draws: usize) -> Result<Grid> {
        let tile = tile_size(self.colors, false, false)?;
        let count = [self.size[0].div_ceil(tile[0] as u16), self.size[1].div_ceil(tile[1] as u16)];
        if count.iter().any(|&n| n == 0 || n > 4095) { return Err(Error::InvalidField); }
        let n = count[0] as usize * count[1] as usize;
        let headroom = (n * 64).saturating_mul(draws).min(512 << 10);
        Ok(Grid {
            tile, count, tsda: (n * 48).next_multiple_of(PAGE),
            initial: (n * 128 + headroom).next_multiple_of(PAGE),
            overflow: (n * 64).next_multiple_of(PAGE),
        })
    }

    fn rendering(&self, grid: &Grid, pool: u32) -> Result<CommandList> {
        let mut rcl = CommandList::new();
        let [w, h] = self.size;
        rcl.tile_rendering_mode_cfg_common(w, h, grid.tile, RenderConfig {
            targets: self.colors.len() as u8, depth: self.depth.map(|d| d.ty),
            early_z_disable: self.depth.is_some(), ..Default::default()
        })?;
        let mut loads = Vec::new();
        let mut stores = Vec::new();
        if let Some(d) = self.depth {
            let (z, stencil) = d.clear.unwrap_or((1.0, 0));
            rcl.zs_clear_values(z, stencil);
            if d.clear.is_none() { loads.push(d.surface); }
            stores.push(d.surface);
        }
        let mut base = 0;
        for (i, c) in self.colors.iter().enumerate() {
            let surface = TileBuffer { buffer: BufferToStore::COLOR[i], ..c.surface };
            if c.clear.is_none() { loads.push(surface); }
            stores.push(surface);
            // Row stride in internal pixels, pending live stride-unit verification (§7).
            rcl.render_target(i as u8, base, grid.tile[0], c.bpp, c.clamp, c.clear.unwrap_or_default())?;
            base += (grid.tile[0] as u16 * grid.tile[1] as u16 / 16) << c.bpp as u8;
        }
        rcl.tile_list_initial_block_size(BlockSize::B128, true);
        rcl.tile_list_set_base(0, pool)?;
        rcl.supertile_cfg(grid.count, grid.count.map(|n| n.div_ceil(255)), false, true, 1)?;
        for y in 0..grid.count[1] {
            for x in 0..grid.count[0] {
                rcl.tile_coordinates(x, y)?;
                // Mixed load actions: initialize SRAM, then restore preserved planes.
                if loads.len() < stores.len() { rcl.clear_render_targets(); }
                for &s in &loads { rcl.load_tile_buffer_general(s, false)?; }
                if !loads.is_empty() { rcl.end_of_loads(); }
                rcl.branch_to_implicit_tile_list(0);
                for &s in &stores { rcl.store_tile_buffer_general(s, 0, false)?; }
                if let Some(output) = self.scanout {
                    rcl.store_tile_buffer_general(output, 0, false)?;
                }
                rcl.end_of_tile_marker();
            }
        }
        rcl.end_of_rendering();
        Ok(rcl)
    }
}

/// Pass-local read-only slabs hold uniforms, descriptors and both lists.
/// No individual record may straddle a slab boundary.
pub struct Encoder<'a, A: V3dPhysAlloc> {
    pub bcl: CommandList,
    pub identity: Identity,
    memory: &'a mut Memory<A>,
    transient: &'a mut Vec<Buffer>,
    slab: Option<(Buffer, usize)>,
}

impl<A: V3dPhysAlloc> Encoder<'_, A> {
    pub fn bytes(&self, buffer: Buffer) -> Result<&[u8]> {
        self.memory.bytes(buffer)
    }

    pub fn upload(&mut self, data: &[u8], align: usize) -> Result<u32> {
        if !align.is_power_of_two() || align > PAGE || data.is_empty() {
            return Err(Error::InvalidField);
        }
        let existing = self.slab.map(|(b, n)| (b, n.next_multiple_of(align)))
            .filter(|(b, n)| data.len() <= b.size().saturating_sub(*n));
        let (buf, off) = if let Some(slot) = existing {
            slot
        } else {
            let bytes = data.len().checked_next_multiple_of(PAGE).ok_or(Error::OutOfMemory)?;
            let buf = self.memory.create(bytes, false)?;
            self.transient.push(buf);
            (buf, 0)
        };
        let end = off + data.len();
        self.memory.bytes_mut(buf)?[off..end].copy_from_slice(data);
        self.slab = Some((buf, end));
        Ok(buf.va() + off as u32)
    }

    pub fn shader(&mut self, state: ShaderState, attributes: &[Attribute]) -> Result<()> {
        if attributes.len() > 31 { return Err(Error::InvalidField); }
        let mut bytes = [0; 32 + 31 * 16];
        bytes[..32].copy_from_slice(&state.encode(self.identity.stepping)?.0);
        for (attr, dst) in attributes.iter().zip(bytes[32..].chunks_exact_mut(16)) {
            dst.copy_from_slice(&attr.encode()?.0);
        }
        let va = self.upload(&bytes[..32 + 16 * attributes.len()], 32)?;
        self.bcl.gl_shader_state(va, attributes.len() as u8)
    }

    pub fn viewport(&mut self, rect: [f32; 4], clip: [u16; 4]) -> Result<()> {
        let [x, y, w, h] = rect;
        self.bcl.clip_window(clip[0], clip[1], clip[2], clip[3]);
        self.bcl.viewport_offset(x + w * 0.5, y + h * 0.5, 0, 0)?;
        self.bcl.clipper_xy_scaling(w * 0.5, -h * 0.5);
        self.bcl.clipper_z_scale_and_offset(0.5, 0.5);
        self.bcl.clipper_z_min_max_clipping_planes(0.0, 1.0);
        Ok(())
    }
}

pub struct Submission {
    pub bcl: Vec<u8>,
    pub rcl: Vec<u8>,
    pub overflows: usize,
}

pub struct Device<M: V3dMmio, A: V3dPhysAlloc> {
    pub identity: Identity,
    io: M,
    memory: Option<Memory<A>>,
    interrupts: bool,
}

impl<M: V3dMmio, A: V3dPhysAlloc> Device<M, A> {
    pub fn new(mut io: M, alloc: A, interrupts: bool) -> Result<Self> {
        reset::power_on(&mut io)?;
        reset::soft_reset(&mut io)?;
        let identity = reset::probe(&mut io)?;
        let mut memory = Memory::new(alloc)?;
        if let Err(e) = memory.install(&mut io) {
            io.write(MMU_CTL, 0);
            io.barrier();
            return Err(e);
        }
        irq::configure(&mut io, interrupts);
        Ok(Self { identity, io, memory: Some(memory), interrupts })
    }

    pub fn io(&self) -> &M { &self.io }

    pub fn allocate(&mut self, size: usize, writable: bool) -> Result<Buffer> {
        self.memory.as_mut().ok_or(Error::DeviceLost)?.create(size, writable)
    }

    pub fn import(&mut self, block: A::Block, size: usize, writable: bool) -> Result<Buffer> {
        self.memory.as_mut().ok_or(Error::DeviceLost)?.insert(block, size, writable)
    }

    /// The caller reserves the entire page-rounded simple-framebuffer range
    /// until free() or device shutdown. No CPU access through this mapping.
    pub fn map_scanout(&mut self, pa: u64, size: usize) -> Result<Buffer> {
        self.memory.as_mut().ok_or(Error::DeviceLost)?.map(pa, size, true)
    }

    pub fn bytes(&self, buf: Buffer) -> Result<&[u8]> {
        self.memory.as_ref().ok_or(Error::DeviceLost)?.bytes(buf)
    }

    pub fn bytes_mut(&mut self, buf: Buffer) -> Result<&mut [u8]> {
        self.memory.as_mut().ok_or(Error::DeviceLost)?.bytes_mut(buf)
    }

    pub fn free(&mut self, buf: Buffer) -> Result<()> {
        self.memory.as_mut().ok_or(Error::DeviceLost)?.free(buf)
    }

    /// Synchronous, for boot and the graphics worker. Each thread gets the
    /// caller's timeout. The RCL is launched only after CT0 has signalled.
    pub fn render(&mut self, pass: &Pass<'_>, draws: usize, timeout_us: u64,
        encode: impl FnOnce(&mut Encoder<'_, A>) -> Result<()>) -> Result<Submission>
    {
        let grid = pass.grid(draws)?;
        let mem = self.memory.as_mut().ok_or(Error::DeviceLost)?;
        let mut temp = Vec::new();
        let mut started = false;
        let io = &mut self.io;
        let result = (|| {
            let pool = mem.create(grid.initial, true)?;
            temp.push(pool);
            let tsda = mem.create(grid.tsda, true)?;
            temp.push(tsda);
            let mut enc = Encoder {
                bcl: CommandList::new(), identity: self.identity,
                memory: mem, transient: &mut temp, slab: None,
            };
            let [w, h] = pass.size;
            enc.bcl.tile_binning_mode_cfg(w, h, grid.tile, BlockSize::B128, BlockSize::B64)?;
            enc.bcl.start_tile_binning();
            enc.bcl.number_of_layers(1)?;
            enc.bcl.prim_list_format(PrimitiveMode::Triangles);
            encode(&mut enc)?;
            enc.bcl.flush();
            let bcl = core::mem::take(&mut enc.bcl).into_bytes();
            let rcl = pass.rendering(&grid, pool.va())?.into_bytes();
            let bin = enc.upload(&bcl, 64)?;
            let render = enc.upload(&rcl, 64)?;
            let bin_end = bin.checked_add(bcl.len() as u32).ok_or(Error::InvalidField)?;
            let render_end = render.checked_add(rcl.len() as u32).ok_or(Error::InvalidField)?;
            started = true;
            mem.sync(io)?;
            cache::invalidate(io)?;
            io.write(CORE + INT_CLR, OUTOMEM | FLDONE);
            io.write(CT0QMA, pool.va());
            io.write(CT0QMS, grid.initial as u32);
            io.write(CT0QTS, tsda.va() | 2);
            io.write(CT0QBA, bin);
            io.write(CT0QEA, bin_end);
            let overflows = complete(io, FLDONE, timeout_us, |io| {
                let chunk = mem.create(grid.overflow, true)?;
                temp.push(chunk);
                mem.sync(io)?;
                io.write(BPOA, chunk.va());
                io.write(BPOS, chunk.size() as u32);
                Ok(())
            })?;
            io.write(CORE + INT_CLR, FRDONE);
            io.write(CT1QBA, render);
            io.write(CT1QEA, render_end);
            complete(io, FRDONE, timeout_us, |_| Err(Error::InvalidField))?;
            cache::clean(io)?;
            Ok(Submission { bcl, rcl, overflows })
        })();
        if started && result.is_err() {
            // Don't return memory to a CPU allocator while the GPU might
            // still be writing to it. Preserve the fault that caused reset.
            irq::configure(io, false);
            if reset::soft_reset(io).and_then(|_| mem.install(io)).is_err() {
                core::mem::forget(self.memory.take());
                return result;
            }
            irq::configure(io, self.interrupts);
        }
        for b in temp { mem.free(b)?; }
        result
    }
}

impl<M: V3dMmio, A: V3dPhysAlloc> Drop for Device<M, A> {
    fn drop(&mut self) {
        if self.memory.is_some() {
            irq::configure(&mut self.io, false);
            self.io.write(MMU_CTL, 0);
            self.io.barrier();
        }
    }
}

fn complete<M: V3dMmio>(io: &mut M, event: u32, timeout: u64,
    mut replenish: impl FnMut(&mut M) -> Result<()>) -> Result<usize>
{
    let start = io.now_us();
    let mut pending = irq::Pending::default();
    let mut overflows = 0;
    loop {
        let raw = irq::take(io);
        let hub = pending.hub | raw.hub;
        let core = pending.core | raw.core;
        if hub & HUB_FAULTS != 0 { return Err(Error::Fault(irq::Fault::capture(io, hub))); }
        if core & event != 0 { return Ok(overflows); }
        let elapsed = io.now_us().wrapping_sub(start);
        if elapsed >= timeout {
            return Err(Error::Timeout(if event == FLDONE { CT0CA } else { CT1CA }));
        }
        if core & OUTOMEM != 0 {
            replenish(io)?;
            overflows += 1;
        }
        pending = io.wait_irq(timeout - elapsed);
    }
}
