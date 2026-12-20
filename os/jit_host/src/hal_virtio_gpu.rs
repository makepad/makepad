//! The HAL backend of a VM with a VirtIO GPU. The driver is
//! `makepad_os_core::virtio::gpu`; this gives it the PAL's PCI and DMA.
//!
//! **No rasterizer.** Commands run against the HAL's tables as on the headless backend: no
//! draw is executed and readbacks of textures answer `NO_RASTER`. What reaches the screen is
//! the clear colour of the window pass, through the 2D scanout. Venus is probed when the
//! device offers it; nothing renders over it yet.
//!
//! The backend answers as `HEADLESS`, so apps and their caches see the same device with and
//! without the GPU.
//!
//! The desktop's display inventory lists the scanout as one output, `Virtual-1` on bus token
//! `virtio:gpu0`, at the size the device reported and with no refresh, which it does not report.

use makepad_hal::buffers::{self, CmdView, PipelineBlob};
use makepad_hal::direct::{normalize_modes, single_screen_snapshot, LinuxDisplayOutput, LinuxDisplaySnapshot};
#[cfg(target_os = "linux")]
use makepad_hal::direct::{match_mode_rate, parse_mode_string, DisplayCommand, DisplayPacing};
use makepad_hal::exec::{self, Gpu, PipeStatus, SubmittedFrame};
use makepad_hal::ledger::Kind;
use makepad_hal::session::{BufferObj, Session, TextureObj, World, HOST};
use makepad_hal::types::*;
use makepad_hal::{Backend, FastMap};
use makepad_os_core::abi::{KernelPalTable, PciDeviceDesc};
use makepad_os_core::virtio::{gpu, DescBuf, DriverQueue, QUEUE_AVAIL_OFFSET, QUEUE_DESC_OFFSET, QUEUE_SIZE, QUEUE_USED_OFFSET};
use std::sync::Mutex;

/// The id the backend is registered under; no platform backend uses it.
const REGISTERED_ID: u32 = 0x5647_5055;
const MAX_TEXTURE: u32 = 16384;
const CHUNK: usize = 1 << 20;
const RESOURCE: u32 = 1;
const VENUS_CTX: u32 = 1;
/// The mode shown when the device reports its scanout as off.
const FALLBACK_MODE: (u32, u32) = (1024, 768);
/// The scanout's connector and bus token in the display inventory and saved profiles.
const DISPLAY_OUTPUT: &str = "Virtual-1";
const DISPLAY_BUS: &str = "virtio:gpu0";
/// Why the inventory refuses a mode other than the one the scanout has.
const NO_MODESET: &str = "the VirtIO GPU scanout keeps the size it started with";

static ON_FIRST_FRAME: Mutex<Option<fn(u64)>> = Mutex::new(None);

/// A one-shot callback for the first window frame, after its scanout flush.
pub fn on_app_first_frame_callback(cb: fn(u64)) {
    *ON_FIRST_FRAME.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
}

struct PalBus {
    pal: &'static KernelPalTable,
    index: u32,
    bars: [(u64, u64); 6],
    dma: *mut u8,
    dma_phys: u64,
    queues: [DriverQueue; 2],
}

// SAFETY: the pointers name DMA memory and BAR mappings this value owns for the life of the
// image; the HAL gives one thread at a time access to the backend that holds it.
unsafe impl Send for PalBus {}

impl PalBus {
    fn at(&self, bar: u8, offset: u64, width: u8) -> Option<u64> {
        let &(va, size) = self.bars.get(usize::from(bar))?;
        let end = offset.checked_add(width.into())?;
        (end <= size && offset % u64::from(width) == 0).then(|| va + offset)
    }
}

impl gpu::Bus for PalBus {
    fn config_read32(&mut self, offset: u16) -> u32 {
        let mut value = 0;
        if (self.pal.pci_config_read32)(self.index, offset, &mut value) != 0 {
            return u32::MAX;
        }
        value
    }
    fn config_write32(&mut self, offset: u16, value: u32) {
        // A refused write leaves decoding off, which the driver sees as a dead device.
        let _ = (self.pal.pci_config_write32)(self.index, offset, value);
    }
    fn map_bar(&mut self, bar: u8) -> bool {
        let Some(slot) = self.bars.get_mut(usize::from(bar)) else { return false };
        let (mut va, mut size) = (0, 0);
        if (self.pal.pci_map_bar)(self.index, bar, 0, &mut va, &mut size) < 0 || va == 0 {
            return false;
        }
        *slot = (va, size);
        true
    }
    fn read(&mut self, bar: u8, offset: u64, width: u8) -> u32 {
        let Some(at) = self.at(bar, offset, width) else { return u32::MAX };
        // SAFETY: `at` checked the aligned access against the BAR's mapping.
        unsafe {
            match width {
                1 => (at as *const u8).read_volatile().into(),
                2 => (at as *const u16).read_volatile().into(),
                _ => (at as *const u32).read_volatile(),
            }
        }
    }
    fn write(&mut self, bar: u8, offset: u64, width: u8, value: u32) {
        let Some(at) = self.at(bar, offset, width) else { return };
        // SAFETY: as in `read`.
        unsafe {
            match width {
                1 => (at as *mut u8).write_volatile(value as u8),
                2 => (at as *mut u16).write_volatile(value as u16),
                _ => (at as *mut u32).write_volatile(value),
            }
        }
    }
    fn dma_address(&self) -> u64 {
        self.dma_phys
    }
    fn dma_write(&mut self, offset: usize, data: &[u8]) {
        if offset.checked_add(data.len()).is_some_and(|end| end <= gpu::DMA_BYTES) {
            // SAFETY: inside the driver's DMA area, and `data` is not part of it.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.dma.add(offset), data.len()) };
        }
    }
    fn dma_read(&mut self, offset: usize, out: &mut [u8]) {
        if offset.checked_add(out.len()).is_some_and(|end| end <= gpu::DMA_BYTES) {
            // SAFETY: as in `dma_write`.
            unsafe { std::ptr::copy_nonoverlapping(self.dma.add(offset), out.as_mut_ptr(), out.len()) };
        }
    }
    fn queue_size(&self) -> u16 {
        QUEUE_SIZE as u16
    }
    fn queue_areas(&self) -> [u64; 3] {
        [QUEUE_DESC_OFFSET as u64, QUEUE_AVAIL_OFFSET as u64, QUEUE_USED_OFFSET as u64]
    }
    fn add_chain(&mut self, queue: usize, request: (u64, u32), response: (u64, u32)) -> Option<u16> {
        self.queues.get_mut(queue)?.add_chain(&[
            DescBuf { addr: request.0, len: request.1, device_writes: false },
            DescBuf { addr: response.0, len: response.1, device_writes: true },
        ])
    }
    fn pop_used(&mut self, queue: usize) -> Option<(u16, u32)> {
        self.queues.get_mut(queue)?.pop_used()
    }
    fn now_ns(&self) -> u64 {
        (self.pal.monotonic_ns)()
    }
    fn relax(&mut self) {
        std::thread::yield_now();
    }
}

/// The scanout's image: one 2D resource over `CHUNK`-sized pieces of DMA memory.
struct Screen {
    driver: gpu::Driver<PalBus>,
    rect: gpu::Rect,
    /// (CPU address, bytes) of each piece, in image order.
    pieces: Vec<(*mut u8, usize)>,
    shown: Option<[u8; 4]>,
    failed: bool,
}

// SAFETY: as for `PalBus`; the pieces are this value's own DMA memory.
unsafe impl Send for Screen {}

impl Screen {
    /// Fills the image with one B, G, R, X pixel and puts it on the display.
    fn show(&mut self, pixel: [u8; 4]) {
        if self.failed || self.shown == Some(pixel) {
            return;
        }
        for &(va, len) in &self.pieces {
            // SAFETY: `va` is this image's DMA piece of `len` bytes, a multiple of 4. The
            // device reads it only inside the transfer below, which waits for its answer.
            let words = unsafe { std::slice::from_raw_parts_mut(va.cast::<u32>(), len / 4) };
            words.fill(u32::from_le_bytes(pixel));
        }
        let rect = self.rect;
        let result = self.driver.transfer_to_host_2d(RESOURCE, rect, rect.width)
            .and_then(|()| self.driver.flush(RESOURCE, rect));
        match result {
            Ok(()) => self.shown = Some(pixel),
            Err(e) => {
                self.failed = true;
                println!("[hal-virtio-gpu] the scanout stopped: {e:?}");
            }
        }
    }
}

fn find(pal: &KernelPalTable) -> Option<u32> {
    if pal.version < 4 {
        return None;
    }
    (0..(pal.pci_device_count)()).find(|&index| {
        let mut desc = PciDeviceDesc::default();
        (pal.pci_device_info)(index, &mut desc) == 0 && desc.vendor_id == gpu::PCI_VENDOR && desc.device_id == gpu::PCI_DEVICE
    })
}

fn dma_alloc(pal: &KernelPalTable, bytes: usize) -> Result<(*mut u8, u64), String> {
    let (mut va, mut phys) = (0, 0);
    if (pal.dma_alloc)(bytes, 0, &mut va, &mut phys) < 0 || va == 0 {
        return Err(format!("no {bytes} bytes of DMA memory"));
    }
    Ok((va as *mut u8, phys))
}

fn open_screen(pal: &'static KernelPalTable, index: u32) -> Result<Screen, String> {
    let (dma, dma_phys) = dma_alloc(pal, gpu::DMA_BYTES)?;
    // SAFETY: two zeroed pages of this allocation, used only by these queues and the device.
    let queues = unsafe { [DriverQueue::bind(dma), DriverQueue::bind(dma.add(gpu::QUEUE_PAGE))] };
    let bus = PalBus { pal, index, bars: [(0, 0); 6], dma, dma_phys, queues };
    let mut driver = gpu::Driver::start(bus).map_err(|(e, _)| {
        if e != gpu::Error::Timeout {
            (pal.dma_free)(dma as u64);
        }
        format!("the device did not start: {e:?}")
    })?;
    let mut pieces = Vec::new();
    let mut entries = Vec::new();
    let result = (|| {
        let info = driver.display_info().map_err(|e| format!("display info: {e:?}"))?;
        let (width, height) = if info.enabled && info.width != 0 && info.height != 0 {
            (info.width, info.height)
        } else {
            FALLBACK_MODE
        };
        if width > MAX_TEXTURE || height > MAX_TEXTURE {
            return Err(format!("a {width}x{height} display"));
        }
        let mut left = width as usize * height as usize * 4;
        while left != 0 {
            let len = left.min(CHUNK);
            let (va, addr) = dma_alloc(pal, len)?;
            pieces.push((va, len));
            entries.push(gpu::MemEntry { addr, len: len as u32 });
            left -= len;
        }
        let rect = gpu::Rect { x: 0, y: 0, width, height };
        driver.create_2d(RESOURCE, gpu::FORMAT_B8G8R8X8, width, height)
            .and_then(|()| driver.attach_backing(RESOURCE, &entries))
            .and_then(|()| driver.set_scanout(RESOURCE, rect))
            .map_err(|e| format!("2D scanout: {e:?}"))?;
        Ok(rect)
    })();
    match result {
        Ok(rect) => Ok(Screen { driver, rect, pieces, shown: None, failed: false }),
        Err(e) => {
            // Only a device that acknowledged its reset holds none of the memory.
            if driver.reset() {
                for (va, _) in pieces {
                    (pal.dma_free)(va as u64);
                }
                (pal.dma_free)(dma as u64);
            }
            Err(e)
        }
    }
}

/// Creates a Venus context and retires one fence on it, to say whether the transport works.
fn probe_venus(driver: &mut gpu::Driver<PalBus>) -> Result<bool, gpu::Error> {
    if !driver.venus()? {
        return Ok(false);
    }
    driver.ctx_create(VENUS_CTX, gpu::CAPSET_VENUS)?;
    let submitted = driver.submit_3d(VENUS_CTX, &[]);
    driver.ctx_destroy(VENUS_CTX)?;
    submitted.map(|()| true)
}

/// The backend to open on this machine, if it has a VirtIO GPU that starts.
pub fn register(pal: &'static KernelPalTable) -> Option<u32> {
    let index = find(pal)?;
    let mut screen = match open_screen(pal, index) {
        Ok(screen) => screen,
        Err(e) => {
            println!("[hal-virtio-gpu] {e}; running headless");
            return None;
        }
    };
    let venus = match probe_venus(&mut screen.driver) {
        Ok(true) => "Venus answers (nothing renders over it yet)",
        Ok(false) => "2D only",
        Err(e) => {
            println!("[hal-virtio-gpu] Venus probe: {e:?}");
            "2D only"
        }
    };
    println!("[hal-virtio-gpu] {}x{} scanout, window clear colour only; {venus}", screen.rect.width, screen.rect.height);
    let screen = Mutex::new(Some(screen));
    makepad_hal::Hal::global().register_backend(REGISTERED_ID, Box::new(move |_| {
        let screen = screen.lock().unwrap_or_else(|e| e.into_inner()).take().ok_or("the VirtIO GPU is already open")?;
        // The device reports no refresh, so the inventory lists the scanout without a mode.
        let mode = (screen.rect.width, screen.rect.height, 0.0);
        let displays = ScanoutDisplays::new(DISPLAY_OUTPUT, Some(DISPLAY_BUS.into()), mode, NO_MODESET);
        Ok(Box::new(VirtioGpuBackend { device: Device { screen, buffers: FastMap::default(), displays } }) as Box<dyn Backend>)
    }));
    Some(REGISTERED_ID)
}

struct Device {
    screen: Screen,
    buffers: FastMap<(u32, Id), Vec<u8>>,
    displays: ScanoutDisplays,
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

struct VirtioGpuBackend {
    device: Device,
}

impl Backend for VirtioGpuBackend {
    fn info(&self) -> HalInfo {
        HalInfo {
            session: 0,
            backend: backend_id::HEADLESS,
            dialect: dialect::NONE,
            flags: info_flags::WINDOW_BADGES | info_flags::SHADER_CONST_TABLE,
            formats: format::all().fold(0, |bits, f| bits | 1 << f),
            msaa: 1,
            dpi: 1.0,
            max_texture: MAX_TEXTURE,
            max_window: [MAX_TEXTURE, MAX_TEXTURE],
            uniform_align: 256,
            max_uniform_block: 65_536,
            ..Default::default()
        }
    }
    fn submit(&mut self, world: &mut World, sid: u32, view: &CmdView) {
        exec::submit(&mut self.device, world, sid, view);
        self.device.displays.flush(world);
    }
    fn step(&mut self, world: &mut World, sid: u32) {
        exec::step_timers(world, sid);
    }
    fn next_due(&self, world: &World, sid: u32) -> Option<u64> {
        exec::next_timer(world, sid)
    }
    fn host_gpu(&mut self) -> Option<&mut dyn Gpu> {
        Some(&mut self.device)
    }
    fn session_closed(&mut self, world: &mut World, sid: u32) {
        self.device.buffers.retain(|(owner, _), _| *owner != sid);
        exec::free_session(world, sid);
    }
}

/// A colour channel in 0..=1 as a byte.
fn channel(c: f32) -> u8 {
    (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

impl Gpu for Device {
    fn texture_create(&mut self, _s: &mut Session, _id: Id, t: &mut TextureObj) -> Result<(), String> {
        if t.w > MAX_TEXTURE || t.h > MAX_TEXTURE {
            return Err(format!("{}x{} is past the device's {MAX_TEXTURE} texels", t.w, t.h));
        }
        Ok(())
    }
    fn texture_update(&mut self, _s: &mut Session, _id: Id, _t: &TextureObj, _mip: u16, _rect: [u32; 4], _layer: u32, _data: &[u8]) {}
    fn texture_destroy(&mut self, _sid: u32, _id: Id) {}
    fn texture_readback(&mut self, s: &mut Session, _id: Id, req: u32, rect: [u32; 4]) {
        s.events.readback(req, readback::NO_RASTER, rect, None);
    }
    fn texture_share(&mut self, s: &mut Session, id: Id) {
        s.events.texture_shared(id, 0);
    }
    fn texture_import(&mut self, _s: &mut Session, _id: Id, _handle: u64, _kind: u32) -> Option<TextureObj> {
        Some(TextureObj { format: format::RGBA8, w: 0, h: 0, depth: 1, mips: 1, usage: usage::SAMPLED, bytes: 0, imported: true, uploaded: 0, lent: None })
    }
    fn buffer_create(&mut self, s: &mut Session, id: Id, b: &mut BufferObj) -> Result<(), String> {
        let len = usize::try_from(b.size).map_err(|_| "buffer size overflow")?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|e| e.to_string())?;
        bytes.resize(len, 0);
        self.buffers.insert((s.id, id), bytes);
        Ok(())
    }
    fn buffer_update_parts(&mut self, s: &mut Session, id: Id, _b: &mut BufferObj, parts: BufferParts<'_>) {
        let Some(bytes) = self.buffers.get_mut(&(s.id, id)) else { return };
        // SAFETY: called inside the `hal_submit` call that lent the parts.
        for (off, data) in unsafe { parts.iter() } {
            let off = off as usize;
            if let Some(to) = off.checked_add(data.len()).and_then(|end| bytes.get_mut(off..end)) {
                to.copy_from_slice(data);
            }
        }
    }
    fn buffer_destroy(&mut self, sid: u32, id: Id) {
        self.buffers.remove(&(sid, id));
    }
    fn buffer_readbacks(&mut self, s: &mut Session, req: u32, ranges: &[BufferReadRange]) {
        let result: Option<Vec<_>> = ranges.iter().enumerate().map(|(order, r)| {
            let source = self.buffers.get(&(s.id, r.id))?.get(r.offset as usize..r.offset.checked_add(r.len)? as usize)?;
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(source.len()).ok()?;
            bytes.extend_from_slice(source);
            Some(makepad_hal::lease::Lease::from_vec(bytes, order as u32))
        }).collect();
        let status = if result.is_some() { readback::OK } else { readback::FAILED };
        s.events.buffer_leases(req, status, result.unwrap_or_default());
    }
    fn buffer_evictable(&mut self, _sid: u32, _id: Id) {}
    fn buffer_copy(&mut self, s: &mut Session, src: Id, dst: Id, src_off: u64, dst_off: u64, len: u64) {
        let range = |at: u64| Some(at as usize..at.checked_add(len)? as usize);
        let (Some(from), Some(to)) = (range(src_off), range(dst_off)) else { return };
        let Some(data) = self.buffers.get(&(s.id, src)).and_then(|b| b.get(from)).map(<[u8]>::to_vec) else { return };
        if let Some(target) = self.buffers.get_mut(&(s.id, dst)).and_then(|b| b.get_mut(to)) {
            target.copy_from_slice(&data);
        }
    }
    fn buffer_clear(&mut self, s: &mut Session, id: Id, off: u64, len: u64) {
        let Some(end) = off.checked_add(len) else { return };
        if let Some(target) = self.buffers.get_mut(&(s.id, id)).and_then(|b| b.get_mut(off as usize..end as usize)) {
            target.fill(0);
        }
    }
    fn pipeline_create(&mut self, _s: &mut Session, _id: Id, _dialect: u32, _blob: &PipelineBlob, _attr: Attr) -> PipeStatus {
        PipeStatus::Ready
    }
    fn pipeline_destroy(&mut self, _sid: u32, _id: Id) -> bool {
        false
    }
    fn frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<SubmittedFrame> {
        let Some(p) = view.frames.get(packet as usize) else {
            s.stats.bad_args += 1;
            return None;
        };
        let start = p.passes.off as usize;
        let Some(passes) = start.checked_add(p.passes.len as usize).and_then(|end| view.passes.get(start..end)) else {
            s.stats.bad_args += 1;
            return None;
        };
        // A window's own pass is the one with no colour texture.
        let window_pass = passes.iter().rfind(|pass| pass.kind != pass_kind::COMPUTE && pass.color.iter().all(|id| id.is_none()));
        let window = kind & !target::FLAGS == target::WINDOW && kind & target::PICK == 0 && window_pass.is_some();
        for pass in passes {
            for id in buffers::pass_colors(view.arena, pass).iter().map(|c| c.id).chain([pass.depth]).filter(|id| !id.is_none()) {
                s.ledger.touch(Kind::Texture, id.index, id.gen, p.frame, now);
            }
        }
        s.frame = p.frame;
        s.stats.frames += 1;
        s.stats.passes += passes.len() as u64;
        if window && !s.windows.get(sid, target).is_ok_and(|w| w.val.is_hosted()) {
            if let Some(pass) = window_pass.filter(|pass| pass.load[0] == pass_load::CLEAR) {
                let [r, g, b, _] = pass.clear[0];
                self.screen.show([channel(b), channel(g), channel(r), 0xff]);
            }
            let cb = ON_FIRST_FRAME.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(cb) = cb {
                cb(now);
            }
        }
        Some(SubmittedFrame { deps: Vec::new(), window })
    }
    fn badges(&self) -> bool {
        true
    }
    fn snapshot(&mut self, s: &mut Session, window: Id, req: u32) {
        let g = s.windows.get(s.id, window).map_or([0.0; 4], |e| e.val.geom);
        s.events.readback(req, readback::NO_RASTER, [0, 0, g[2] as u32, g[3] as u32], None);
    }
    fn window_closed(&mut self, _sid: u32, _id: Id) {}
    fn completes_inline(&self) -> bool {
        true
    }
    fn os(&mut self, sid: u32, cmd: exec::OsCmd) -> bool {
        self.displays.os(sid, &cmd)
    }
}
