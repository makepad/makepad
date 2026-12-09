//! PCI HDA audio for the resident image. The control worker owns the codecs;
//! each controller's device thread owns its running PCM rings.
use intel_hda::{
    regs, AudioEndpoint, EndpointDir, HdaController, HdaError, HdaStream, DEFAULT_PERIODS,
    DEFAULT_PERIOD_FRAMES,
};
use makepad_hal::audio_host::{self, MakepadOsAudioHost};
use makepad_hal::media::{audio_dir, AudioBlock, AudioDeviceInfo, AudioEntry, EntrySlot};
use makepad_os_core::{
    abi::{KernelPalTable, PciDeviceDesc, DMA_FLAG_BELOW_4G},
    drv::{DmaAlloc, DmaMem, Mmio},
    hal::HalError,
    pci::{ConfigAccess, PCI_BAR_IO},
};
use makepad_os_jit_host::hal_mali::{PalClock, PalMmio as PalMmioView};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

struct PalHdaTransport {
    pal: &'static KernelPalTable,
    index: u32,
}

impl ConfigAccess for PalHdaTransport {
    fn read32(&self, off: u16) -> u32 {
        let mut value = u32::MAX;
        (self.pal.pci_config_read32)(self.index, off, &mut value);
        value
    }
    fn write32(&self, off: u16, value: u32) {
        (self.pal.pci_config_write32)(self.index, off, value);
    }
}

struct Dma {
    va: usize,
    bus: u64,
    len: usize,
}

impl Dma {
    fn addr(&self, off: usize, len: usize) -> usize {
        assert!(off <= self.len && len <= self.len - off);
        self.va + off
    }
}

// The PAL owns the coherent mapping until the driver explicitly stops DMA and
// calls free. The PCM copy only accesses a completed period. Ring words must
// be accessed in a single transaction while the device is updating the ring.
impl DmaMem for Dma {
    fn bus(&self) -> u64 {
        self.bus
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        let addr = self.addr(off, dst.len());
        // SAFETY: the live PAL mapping covers this range and is disjoint from dst.
        unsafe { std::ptr::copy_nonoverlapping(addr as *const u8, dst.as_mut_ptr(), dst.len()) }
    }
    fn write(&self, off: usize, src: &[u8]) {
        let addr = self.addr(off, src.len());
        // SAFETY: the live PAL mapping covers the completed period and is disjoint from src.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, src.len()) }
    }
    fn r32(&self, off: usize) -> u32 {
        let addr = self.addr(off, 4);
        assert_eq!(addr % 4, 0);
        // SAFETY: an aligned little-endian word in the live x86 DMA mapping.
        unsafe { (addr as *const u32).read_volatile() }
    }
    fn w32(&self, off: usize, value: u32) {
        let addr = self.addr(off, 4);
        assert_eq!(addr % 4, 0);
        // SAFETY: as for r32.
        unsafe { (addr as *mut u32).write_volatile(value) }
    }
    fn r64(&self, off: usize) -> u64 {
        let addr = self.addr(off, 8);
        assert_eq!(addr % 8, 0);
        // SAFETY: an aligned little-endian word in the live x86 DMA mapping.
        unsafe { (addr as *const u64).read_volatile() }
    }
    fn w64(&self, off: usize, value: u64) {
        let addr = self.addr(off, 8);
        assert_eq!(addr % 8, 0);
        // SAFETY: as for r64.
        unsafe { (addr as *mut u64).write_volatile(value) }
    }
}

impl DmaAlloc for PalHdaTransport {
    type Buf = Dma;
    fn alloc(&mut self, len: usize, below_4g: bool) -> Result<Dma, HalError> {
        let mut va = 0;
        let mut bus = 0;
        let flags = if below_4g { DMA_FLAG_BELOW_4G } else { 0 };
        if (self.pal.dma_alloc)(len, flags, &mut va, &mut bus) != 0 || va == 0 {
            return Err(HalError::OutOfMemory);
        }
        Ok(Dma { va: va as usize, bus, len })
    }
    fn free(&mut self, buf: Dma) {
        (self.pal.dma_free)(buf.va as u64);
    }
}

struct Stream {
    ring: (u8, HdaStream<Dma>),
    status_register: u32,
}
type Callbacks = Vec<Arc<EntrySlot>>;
const FRAMES: usize = DEFAULT_PERIOD_FRAMES;
const RING_FRAMES: usize = FRAMES * DEFAULT_PERIODS;
const IRQ_TIMEOUT_NS: i64 = 5_000_000;
type Planes = [[f32; FRAMES]; 2];

fn call_entry(entry: &AudioEntry, device: u64, sample_time: f64, host_time: u64, pcm: &mut Planes) {
    let mut planes = [pcm[0].as_mut_ptr(), pcm[1].as_mut_ptr()];
    let mut block = AudioBlock {
        device,
        sample_rate: 48_000.,
        sample_time,
        host_time,
        rate_scalar: 1.,
        has_time: 1,
        frames: FRAMES as u32,
        channels: 2,
        planes: planes.as_mut_ptr(),
    };
    // SAFETY: the caller holds its EntrySlot. Both scratch planes and the pointer
    // array live for this call and have the exact dimensions in the block.
    unsafe { entry.call(&mut block) }
}

struct PumpEndpoint {
    device: u64,
    dir: EndpointDir,
    stream: Option<Stream>,
    callbacks: Callbacks,
    period: usize,
}

impl PumpEndpoint {
    fn pump(&mut self, mmio: PalMmioView, wall_ticks: u64, now: u64, scratch: &mut Planes, mix: &mut Planes) {
        let Some(active) = &mut self.stream else { return };
        // Clear BCIS promptly so the next period can signal another MSI even
        // while control is reading ELD. Control handles the two error bits.
        if mmio.r8(active.status_register) & 4 != 0 {
            mmio.w8(active.status_register, 4);
        }
        let stream = &mut active.ring.1;
        let pos = stream.hw_pos_bytes(&mmio, None) as usize / 4;
        let behind = (pos + RING_FRAMES - self.period * FRAMES) % RING_FRAMES;
        let mut offset = -(behind as i64);
        if self.dir == EndpointDir::Output {
            // The completed period will next play one ring revolution after its last start.
            offset += RING_FRAMES as i64;
        }
        let mut timestamp = || {
            let frame = wall_ticks as f64 / 500.0 + offset as f64;
            let ns = now.saturating_add_signed(offset * 1_000_000_000 / 48_000);
            offset += FRAMES as i64;
            (frame, ns)
        };
        let callbacks = &self.callbacks;
        let device = self.device;
        let periods = match self.dir {
            EndpointDir::Output => stream.pump_output(&mmio, None, |samples| {
                let (frame, ns) = timestamp();
                mix.fill([0.; FRAMES]);
                for slot in callbacks {
                    scratch.fill([0.; FRAMES]);
                    slot.with(|e| call_entry(e, device, frame, ns, scratch));
                    for (dst, src) in mix.iter_mut().flatten().zip(scratch.iter().flatten()) {
                        *dst += *src;
                    }
                }
                for (i, pair) in samples.chunks_exact_mut(2).enumerate() {
                    for ch in 0..2 {
                        pair[ch] = (mix[ch][i].clamp(-1., 1.) * 32767.) as i16;
                    }
                }
            }),
            EndpointDir::Input => stream.pump_input(&mmio, None, |samples| {
                let (frame, ns) = timestamp();
                for slot in callbacks {
                    slot.with(|e| {
                        for (i, pair) in samples.chunks_exact(2).enumerate() {
                            scratch[0][i] = f32::from(pair[0]) / 32768.;
                            scratch[1][i] = f32::from(pair[1]) / 32768.;
                        }
                        call_entry(e, device, frame, ns, scratch);
                    });
                }
            }),
        };
        self.period = (self.period + periods) % DEFAULT_PERIODS;
    }
}

// One outstanding exchange per controller. Both the old ring and the old
// callback vector go back through this slot and are destroyed on control.
struct Change {
    endpoint: usize,
    replace_stream: bool,
    stream: Option<Stream>,
    callbacks: Callbacks,
    done: bool,
}

#[derive(Default)]
struct Mailbox {
    change: Mutex<Option<Change>>,
    returned: Condvar,
    pending: AtomicBool,
}

struct Pump {
    mailbox: Arc<Mailbox>,
    thread: thread::Thread,
}

impl Pump {
    fn exchange(&self, change: Change) -> Option<Stream> {
        let mut slot = self.mailbox.change.lock().unwrap();
        *slot = Some(change);
        self.mailbox.pending.store(true, Ordering::Release);
        self.thread.unpark();
        slot = self.mailbox.returned.wait_while(slot, |s| !s.as_ref().unwrap().done).unwrap();
        slot.take().unwrap().stream
    }

    fn start(
        pal: &'static KernelPalTable,
        mmio: PalMmioView,
        mut irq: Option<u32>,
        mut endpoints: Vec<PumpEndpoint>,
    ) -> std::io::Result<Self> {
        let mailbox = Arc::new(Mailbox::default());
        let inbox = mailbox.clone();
        let mut active = Vec::with_capacity(endpoints.len());
        let thread = thread::Builder::new()
            .name("hda-pcm".into())
            .spawn(move || {
                let mut last = mmio.r32(regs::REG_WALCLK);
                let mut ticks = u64::from(last);
                let mut seq = 0;
                let mut scratch = [[0.; FRAMES]; 2];
                let mut mix = [[0.; FRAMES]; 2];
                loop {
                    // A pump with streams never blocks on a change: it takes it at a later
                    // period. An idle pump sleeps on the mutex until `exchange` waits on
                    // `returned` and lets go of it, then takes the change before parking.
                    if inbox.pending.load(Ordering::Acquire) {
                        let slot = if active.is_empty() {
                            Some(inbox.change.lock().unwrap())
                        } else {
                            inbox.change.try_lock().ok()
                        };
                        if let Some(mut slot) = slot {
                            if let Some(c) = slot.as_mut() {
                                let ep = &mut endpoints[c.endpoint];
                                if c.replace_stream {
                                    std::mem::swap(&mut ep.stream, &mut c.stream);
                                    ep.period = 0;
                                    if ep.stream.is_some() {
                                        active.push(c.endpoint);
                                    } else {
                                        active.retain(|i| *i != c.endpoint);
                                    }
                                }
                                std::mem::swap(&mut ep.callbacks, &mut c.callbacks);
                                c.done = true;
                                inbox.pending.store(false, Ordering::Release);
                                inbox.returned.notify_one();
                            }
                        }
                    }
                    let wall = mmio.r32(regs::REG_WALCLK);
                    ticks += u64::from(wall.wrapping_sub(last));
                    last = wall;
                    let now = (pal.monotonic_ns)();
                    for &idx in &active {
                        endpoints[idx].pump(mmio, ticks, now, &mut scratch, &mut mix);
                    }
                    if active.is_empty() {
                        thread::park();
                    } else if let Some(handle) = irq {
                        let result = (pal.pci_irq_wait)(handle, seq, IRQ_TIMEOUT_NS);
                        match result {
                            n if n >= 0 => seq = n as u32,
                            -110 | -4 => {} // ETIMEDOUT, EINTR
                            _ => irq = None,
                        }
                    } else {
                        thread::park_timeout(Duration::from_nanos(IRQ_TIMEOUT_NS as u64));
                    }
                }
            })?
            .thread()
            .clone();
        Ok(Self { mailbox, thread })
    }
}

#[derive(Default)]
struct Selection {
    // HAL slot indices refer to the order in AudioUse for a session and direction.
    devices: Vec<u64>,
    entries: BTreeMap<u32, Arc<EntrySlot>>,
}

#[derive(Default)]
struct Requests {
    by_session: BTreeMap<(u32, u32), Selection>,
    changed: bool,
}

#[derive(Default)]
struct Host {
    devices: Mutex<Arc<Vec<AudioDeviceInfo>>>,
    dirty: AtomicBool,
    requests: Mutex<Requests>,
    wake_control: Condvar,
}

impl MakepadOsAudioHost for Host {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        let snapshot = self.devices.lock().unwrap().clone();
        (*snapshot).clone()
    }
    fn take_devices_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire) && self.dirty.swap(false, Ordering::AcqRel)
    }
    fn use_devices(&self, session: u32, dir: u32, _: u32, devices: &[u64]) {
        let mut requests = self.requests.lock().unwrap();
        let selection = requests.by_session.entry((session, dir)).or_default();
        if selection.devices != devices {
            selection.devices.clear();
            selection.devices.extend_from_slice(devices);
            for index in 0..devices.len() {
                selection.entries.entry(index as u32).or_default();
            }
            requests.changed = true;
            self.wake_control.notify_one();
        }
    }
    fn set_entry(&self, session: u32, dir: u32, index: u32, entry: Option<AudioEntry>) {
        let slot = self
            .requests
            .lock()
            .unwrap()
            .by_session
            .entry((session, dir))
            .or_default()
            .entries
            .entry(index)
            .or_default()
            .clone();
        slot.replace(entry);
    }
    fn session_closed(&self, session: u32) {
        for dir in [audio_dir::INPUT, audio_dir::OUTPUT] {
            let removed = self.requests.lock().unwrap().by_session.remove(&(session, dir));
            if let Some(selection) = removed {
                for slot in selection.entries.into_values() {
                    slot.replace(None);
                }
            }
        }
        self.requests.lock().unwrap().changed = true;
        self.wake_control.notify_one();
    }
}

type Routes = BTreeMap<(u32, u64), Callbacks>;

impl Requests {
    fn routes(&self) -> Routes {
        let mut routes = Routes::new();
        for (&(_, dir), selection) in &self.by_session {
            for (index, &device) in selection.devices.iter().enumerate() {
                routes.entry((dir, device)).or_default().push(selection.entries[&(index as u32)].clone());
            }
        }
        routes
    }
}

impl Host {
    fn publish(&self, cards: &[Card]) {
        let mut devices = Vec::new();
        let mut default = [true; 2];
        for card in cards {
            for (ep, route) in card.controller.endpoints().iter().zip(&card.routes) {
                if ep.connected {
                    let kind = direction(ep);
                    let is_default = !route.failed && std::mem::take(&mut default[kind as usize]);
                    devices.push(AudioDeviceInfo {
                        id: route.id,
                        kind,
                        is_default,
                        has_failed: route.failed,
                        channels: 2,
                        name: ep.default_device_name.clone(),
                    });
                }
            }
        }
        let old = self.devices.lock().unwrap().clone();
        if *old != devices {
            *self.devices.lock().unwrap() = Arc::new(devices);
            self.dirty.store(true, Ordering::Release);
            makepad_hal::hal_wake();
        }
    }
}

fn direction(ep: &AudioEndpoint) -> u32 {
    match ep.dir {
        EndpointDir::Input => audio_dir::INPUT,
        EndpointDir::Output => audio_dir::OUTPUT,
    }
}

struct Route {
    id: u64,
    callbacks: Callbacks,
    failed: bool,
    stopping: Option<u8>,
}

struct Card {
    controller: HdaController<PalMmioView, PalHdaTransport>,
    transport: PalHdaTransport,
    pump: Pump,
    routes: Vec<Route>,
    poll_error: Option<HdaError>,
}

impl Card {
    fn probe(
        pal: &'static KernelPalTable,
        pci: u32,
        desc: PciDeviceDesc,
        ordinal: u8,
    ) -> Result<Self, String> {
        let mut va = 0;
        let mut size = 0;
        if desc.bars[0].flags & PCI_BAR_IO != 0
            || (pal.pci_map_bar)(pci, 0, 0, &mut va, &mut size) != 0
            || va == 0
            || va % 8 != 0
            || size < u64::from(regs::sd_base(30))
            || va.checked_add(size).is_none()
        {
            return Err("unavailable HDA register BAR".into());
        }
        let mmio = PalMmioView::from_va(va);
        let mut transport = PalHdaTransport { pal, index: pci };
        let cfg = PalHdaTransport { pal, index: pci };
        let controller =
            HdaController::probe_and_init(ordinal, mmio, &cfg, &mut transport, &PalClock::new(pal))
                .map_err(|e| format!("{e:?}"))?;
        let mut handle = 0;
        let irq = ((pal.pci_enable_irq)(pci, 0, &mut handle) == 0).then_some(handle);
        let addr = desc.addr;
        let bdf = (u64::from(addr.segment) << 16)
            | (u64::from(addr.bus) << 8)
            | (u64::from(addr.dev) << 3)
            | u64::from(addr.func);
        let mut routes = Vec::new();
        let mut endpoints = Vec::new();
        for ep in controller.endpoints() {
            // Stable across PCI enumeration, disconnects, and ELD name changes.
            let id = (bdf << 16) | (u64::from(ep.cad) << 8) | u64::from(ep.pin_nid);
            routes.push(Route { id, callbacks: Vec::new(), failed: false, stopping: None });
            endpoints.push(PumpEndpoint {
                device: id,
                dir: ep.dir,
                stream: None,
                callbacks: Vec::new(),
                period: 0,
            });
        }
        println!(
            "[hda] {:04x}:{:04x} at {:04x}:{:02x}:{:02x}.{}: {} endpoints",
            desc.vendor_id,
            desc.device_id,
            addr.segment,
            addr.bus,
            addr.dev,
            addr.func,
            routes.len()
        );
        let pump = match Pump::start(pal, mmio, irq, endpoints) {
            Ok(pump) => pump,
            Err(error) => {
                controller.shutdown(&mut transport, &PalClock::new(pal));
                return Err(error.to_string());
            }
        };
        Ok(Self { controller, transport, pump, routes, poll_error: None })
    }

    fn reconcile(&mut self, wanted: &Routes, clock: &PalClock) -> bool {
        let mut changed = false;
        // Release all deselected routes before opening any: two pins can use the same DAC.
        for opening in [false, true] {
            for (idx, route) in self.routes.iter_mut().enumerate() {
                if let Some(tag) = route.stopping {
                    if opening {
                        continue;
                    }
                    match self.controller.close_stream(tag, &mut self.transport, clock) {
                        Err(HdaError::StreamResetTimeout) => continue,
                        result => {
                            if let Err(e) = result {
                                eprintln!("[hda] disconnect {:#x}: {e:?}", route.id);
                            }
                            route.stopping = None;
                        }
                    }
                }
                let ep = &self.controller.endpoints()[idx];
                let callbacks = wanted.get(&(direction(ep), route.id)).filter(|_| ep.connected);
                let next = callbacks.map(Vec::as_slice).unwrap_or_default();
                if opening == next.is_empty() {
                    continue;
                }
                if next.is_empty() && route.failed {
                    changed = true;
                    route.failed = false;
                }
                if next.len() == route.callbacks.len()
                    && next.iter().zip(&route.callbacks).all(|(a, b)| Arc::ptr_eq(a, b))
                {
                    continue;
                }
                let mut stream = None;
                if opening && route.callbacks.is_empty() {
                    let result = match ep.dir {
                        EndpointDir::Input => {
                            self.controller.open_input_detached(idx, &mut self.transport, clock)
                        }
                        EndpointDir::Output => {
                            self.controller.open_output_detached(idx, &mut self.transport, clock)
                        }
                    };
                    match result {
                        Ok(ring) => {
                            let sd = self.controller.stream_descriptor(ring.0).unwrap();
                            stream = Some(Stream { ring, status_register: regs::sd_base(sd) + regs::SD_STS });
                        }
                        Err(error) => {
                            if !route.failed {
                                eprintln!("[hda] open {:#x}: {error:?}", route.id);
                                route.failed = true;
                                changed = true;
                            }
                            continue;
                        }
                    }
                }
                let replace_stream = stream.is_some() || !opening;
                let old = self.pump.exchange(Change {
                    endpoint: idx,
                    stream,
                    replace_stream,
                    callbacks: next.to_vec(),
                    done: false,
                });
                if let Some(old) = old {
                    let tag = old.ring.0;
                    if let Err(e) =
                        self.controller.close_detached_stream(old.ring, &mut self.transport, clock)
                    {
                        eprintln!("[hda] close {:#x}: {e:?}", route.id);
                        if e == HdaError::StreamResetTimeout {
                            route.stopping = Some(tag);
                        }
                    }
                }
                route.callbacks = next.to_vec();
                changed |= std::mem::take(&mut route.failed);
            }
        }
        changed
    }
}

pub fn init(pal: &'static KernelPalTable) {
    let mut functions = Vec::new();
    for pci in 0..(pal.pci_device_count)() {
        let mut desc = PciDeviceDesc::default();
        if (pal.pci_device_info)(pci, &mut desc) == 0 && (desc.class, desc.subclass) == (4, 3) {
            functions.push((pci, desc));
        }
    }
    if functions.is_empty() {
        return;
    }
    let host = Arc::new(Host::default());
    audio_host::register(host.clone());
    if let Err(e) = thread::Builder::new().name("hda-control".into()).spawn(move || {
        let mut cards = Vec::new();
        for (pci, desc) in functions {
            match Card::probe(pal, pci, desc, cards.len() as u8) {
                Ok(card) => cards.push(card),
                Err(error) => eprintln!("[hda] PCI function {pci}: {error}"),
            }
        }
        if cards.is_empty() {
            return;
        }
        host.publish(&cards);
        let clock = PalClock::new(pal);
        let mut routes = Routes::new();
        loop {
            let guard = host.requests.lock().unwrap();
            let (mut requests, _) = host
                .wake_control
                .wait_timeout_while(guard, Duration::from_millis(100), |r| !r.changed)
                .unwrap();
            if std::mem::take(&mut requests.changed) {
                routes = requests.routes();
            }
            drop(requests);
            let mut changed = false;
            for card in &mut cards {
                match card.controller.poll_events(&clock) {
                    Ok(dirty) => {
                        changed |= dirty;
                        card.poll_error = None;
                    }
                    Err(error) if card.poll_error != Some(error) => {
                        eprintln!("[hda] controller {}: {error:?}", card.transport.index);
                        card.poll_error = Some(error);
                    }
                    Err(_) => {}
                }
                changed |= card.reconcile(&routes, &clock);
            }
            if changed {
                host.publish(&cards);
            }
        }
    }) {
        eprintln!("[hda] control thread: {e}");
    }
}
