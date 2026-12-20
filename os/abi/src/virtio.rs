pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
/// `struct virtio_input_event` on the wire, little-endian.
pub const INPUT_EVENT_LEN: usize = 8;

/// One input event, as Linux's evdev names them: a key or button (`EV_KEY`, value 1 down,
/// 0 up, 2 repeat), a relative or absolute axis, or `EV_SYN`, which ends a group of events
/// that happened together.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtioInputEvent {
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

impl VirtioInputEvent {
    pub const fn new(event_type: u16, code: u16, value: i32) -> Self {
        Self { event_type, code, value }
    }

    pub fn to_le_bytes(self) -> [u8; INPUT_EVENT_LEN] {
        let mut b = [0u8; INPUT_EVENT_LEN];
        b[0..2].copy_from_slice(&self.event_type.to_le_bytes());
        b[2..4].copy_from_slice(&self.code.to_le_bytes());
        b[4..8].copy_from_slice(&self.value.to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: [u8; INPUT_EVENT_LEN]) -> Self {
        Self { event_type: u16::from_le_bytes([b[0], b[1]]), code: u16::from_le_bytes([b[2], b[3]]), value: i32::from_le_bytes([b[4], b[5], b[6], b[7]]) }
    }
}

/// The guest side of VirtIO-GPU on modern VirtIO PCI, from `os/docs/hw/vmm/virtio-gpu-pci.md`:
/// wire framing and one driver for every guest. The driver reaches the machine only through
/// [`gpu::Bus`], so the kernel, the JIT image and the in-process tests share it.
pub mod gpu {
    pub const PCI_VENDOR: u16 = 0x1af4;
    pub const PCI_DEVICE: u16 = 0x1050;

    pub const F_VIRGL: u64 = 1;
    pub const F_RESOURCE_UUID: u64 = 1 << 2;
    pub const F_RESOURCE_BLOB: u64 = 1 << 3;
    pub const F_CONTEXT_INIT: u64 = 1 << 4;
    const F_VERSION_1: u64 = 1 << 32;
    const WANTED: u64 = F_VIRGL | F_RESOURCE_UUID | F_RESOURCE_BLOB | F_CONTEXT_INIT;

    pub const CAPSET_VENUS: u32 = 4;
    pub const FORMAT_B8G8R8X8: u32 = 2;
    pub const BLOB_MEM_GUEST: u32 = 1;
    pub const BLOB_MEM_HOST3D: u32 = 2;
    pub const BLOB_FLAG_MAPPABLE: u32 = 1;

    pub const HDR_LEN: usize = 24;
    pub const FLAG_FENCE: u32 = 1;
    pub const FLAG_RING_IDX: u32 = 2;

    pub const GET_DISPLAY_INFO: u32 = 0x100;
    pub const RESOURCE_CREATE_2D: u32 = 0x101;
    pub const RESOURCE_UNREF: u32 = 0x102;
    pub const SET_SCANOUT: u32 = 0x103;
    pub const RESOURCE_FLUSH: u32 = 0x104;
    pub const TRANSFER_TO_HOST_2D: u32 = 0x105;
    pub const RESOURCE_ATTACH_BACKING: u32 = 0x106;
    pub const GET_CAPSET_INFO: u32 = 0x108;
    pub const RESOURCE_CREATE_BLOB: u32 = 0x10c;
    pub const CTX_CREATE: u32 = 0x200;
    pub const CTX_DESTROY: u32 = 0x201;
    pub const CTX_ATTACH_RESOURCE: u32 = 0x202;
    pub const SUBMIT_3D: u32 = 0x207;
    pub const RESOURCE_MAP_BLOB: u32 = 0x208;
    pub const RESOURCE_UNMAP_BLOB: u32 = 0x209;
    pub const UPDATE_CURSOR: u32 = 0x300;
    pub const MOVE_CURSOR: u32 = 0x301;

    pub const RESP_OK_NODATA: u32 = 0x1100;
    pub const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
    pub const RESP_OK_CAPSET_INFO: u32 = 0x1102;
    pub const RESP_OK_MAP_INFO: u32 = 0x1106;

    /// The driver's DMA area: two queue pages, the response page, then the request.
    pub const QUEUE_PAGE: usize = 4096;
    const RESPONSE_AT: usize = 2 * QUEUE_PAGE;
    const REQUEST_AT: usize = 3 * QUEUE_PAGE;
    pub const DMA_BYTES: usize = 16 * QUEUE_PAGE;
    pub const REQUEST_BYTES: usize = DMA_BYTES - REQUEST_AT;

    const CONTROL: usize = 0;
    const CURSOR: usize = 1;
    const RESET_TIMEOUT_NS: u64 = 1_000_000_000;
    const COMMAND_TIMEOUT_NS: u64 = 5_000_000_000;

    /// A `virtio_gpu_ctrl_hdr`.
    pub fn header(kind: u32, flags: u32, fence: u64, ctx: u32, ring: u8) -> [u8; HDR_LEN] {
        let mut h = [0; HDR_LEN];
        put(&mut h, 0, kind);
        put(&mut h, 4, flags);
        h[8..16].copy_from_slice(&fence.to_le_bytes());
        put(&mut h, 16, ctx);
        h[20] = ring;
        h
    }

    /// An unfenced request of `N` bytes: the header, then `words` as little-endian dwords.
    pub fn request<const N: usize>(kind: u32, ctx: u32, words: &[u32]) -> [u8; N] {
        let mut r = [0; N];
        r[..HDR_LEN].copy_from_slice(&header(kind, 0, 0, ctx, 0));
        for (i, &w) in words.iter().enumerate() {
            put(&mut r, HDR_LEN + 4 * i, w);
        }
        r
    }

    fn put(out: &mut [u8], at: usize, value: u32) {
        out[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn get(data: &[u8], at: usize) -> u32 {
        let mut b = [0; 4];
        b.copy_from_slice(&data[at..at + 4]);
        u32::from_le_bytes(b)
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Rect {
        pub x: u32,
        pub y: u32,
        pub width: u32,
        pub height: u32,
    }

    /// One `virtio_gpu_mem_entry`: a physically contiguous piece of a resource's backing.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct MemEntry {
        pub addr: u64,
        pub len: u32,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct DisplayInfo {
        pub width: u32,
        pub height: u32,
        pub enabled: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Error {
        /// Not a modern VirtIO GPU, or one without the capabilities the driver needs.
        Unsupported,
        /// The device did not answer in time. It was reset and takes no more commands.
        Timeout,
        /// The device answered with something that is no reply to the request.
        BadResponse,
        /// The device refused the command with this `VIRTIO_GPU_RESP_ERR_*` code.
        Device(u32),
        /// The request does not fit the DMA area.
        TooLarge,
        /// The driver gave up on the device earlier.
        Dead,
    }

    /// What one guest environment does for the driver. `read` and `write` take naturally
    /// aligned accesses of `width` 1, 2 or 4 bytes inside a BAR `map_bar` answered true for.
    pub trait Bus {
        fn config_read32(&mut self, offset: u16) -> u32;
        fn config_write32(&mut self, offset: u16, value: u32);
        fn map_bar(&mut self, bar: u8) -> bool;
        fn read(&mut self, bar: u8, offset: u64, width: u8) -> u32;
        fn write(&mut self, bar: u8, offset: u64, width: u8, value: u32);
        /// The device address of `DMA_BYTES` zeroed, contiguous bytes owned by this driver.
        fn dma_address(&self) -> u64;
        fn dma_write(&mut self, offset: usize, data: &[u8]);
        fn dma_read(&mut self, offset: usize, out: &mut [u8]);
        /// The ring size of queue 0 (`controlq`) and 1 (`cursorq`).
        fn queue_size(&self) -> u16;
        /// Offsets of the descriptor, driver and device areas inside a queue's page.
        fn queue_areas(&self) -> [u64; 3];
        /// Posts a readable request and a writable response; the chain's head.
        fn add_chain(&mut self, queue: usize, request: (u64, u32), response: (u64, u32)) -> Option<u16>;
        /// A finished chain: its head and the bytes the device wrote.
        fn pop_used(&mut self, queue: usize) -> Option<(u16, u32)>;
        fn now_ns(&self) -> u64;
        /// Called between polls.
        fn relax(&mut self);
    }

    /// Where one VirtIO structure lies.
    #[derive(Clone, Copy, Default)]
    struct Region {
        bar: u8,
        offset: u64,
        len: u64,
    }

    pub struct Driver<B: Bus> {
        bus: B,
        common: Region,
        notify: Region,
        device: Region,
        shm: Option<Region>,
        multiplier: u64,
        notify_at: [u64; 2],
        features: u64,
        fence: u64,
        dead: bool,
    }

    impl<B: Bus> Driver<B> {
        /// Takes the function behind `bus` through reset and feature negotiation, and starts
        /// both queues. A failure leaves the device reset, so the DMA area is free again
        /// unless the error is `Timeout`.
        pub fn start(bus: B) -> Result<Self, (Error, B)> {
            let mut d = Self {
                bus,
                common: Region::default(),
                notify: Region::default(),
                device: Region::default(),
                shm: None,
                multiplier: 0,
                notify_at: [0; 2],
                features: 0,
                fence: 0,
                dead: false,
            };
            match d.init() {
                Ok(()) => Ok(d),
                Err(e) => {
                    let e = if d.common.len != 0 && !d.reset() { Error::Timeout } else { e };
                    Err((e, d.bus))
                }
            }
        }

        fn find_capabilities(&mut self) -> Result<(), Error> {
            let id = self.bus.config_read32(0);
            if id != u32::from(PCI_VENDOR) | u32::from(PCI_DEVICE) << 16 || self.bus.config_read32(4) & 0x0010_0000 == 0 {
                return Err(Error::Unsupported);
            }
            let mut at = (self.bus.config_read32(0x34) & 0xfc) as u16;
            let mut found = [false; 3];
            // A list in 192 bytes of 4-byte aligned entries: the bound also ends a loop.
            for _ in 0..48 {
                if at < 0x40 {
                    break;
                }
                let head = self.bus.config_read32(at);
                let [vendor, next, len, kind] = head.to_le_bytes();
                if vendor == 9 && len >= 16 && u16::from(len) <= 256 - at {
                    let [bar, shmid, ..] = self.bus.config_read32(at + 4).to_le_bytes();
                    let mut region = Region { bar, offset: self.bus.config_read32(at + 8).into(), len: self.bus.config_read32(at + 12).into() };
                    if bar < 6 {
                        match kind {
                            1 if !found[0] => (self.common, found[0]) = (region, true),
                            2 if !found[1] && len >= 20 => {
                                (self.notify, found[1]) = (region, true);
                                self.multiplier = self.bus.config_read32(at + 16).into();
                            }
                            4 if !found[2] => (self.device, found[2]) = (region, true),
                            8 if shmid == 1 && len >= 24 => {
                                region.offset |= u64::from(self.bus.config_read32(at + 16)) << 32;
                                region.len |= u64::from(self.bus.config_read32(at + 20)) << 32;
                                self.shm = Some(region);
                            }
                            _ => {}
                        }
                    }
                }
                at = u16::from(next & 0xfc);
            }
            if found != [true; 3] || self.common.len < 0x38 || self.device.len < 16 {
                self.common.len = 0;
                return Err(Error::Unsupported);
            }
            Ok(())
        }

        fn init(&mut self) -> Result<(), Error> {
            self.find_capabilities()?;
            // Memory decoding and bus mastering; the status half is written as zero.
            let command = self.bus.config_read32(4) & 0xffff;
            self.bus.config_write32(4, command | 6);
            for region in [self.common, self.notify, self.device] {
                if !self.bus.map_bar(region.bar) {
                    self.common.len = 0;
                    return Err(Error::Unsupported);
                }
            }
            if !self.reset() {
                return Err(Error::Timeout);
            }
            // The reset that opens a bring-up is the one after which commands may follow.
            self.dead = false;
            self.set(0x14, 1, 1);
            self.set(0x14, 1, 3);
            let mut offered = 0;
            for bank in 0..2 {
                self.set(0, 4, bank);
                offered |= u64::from(self.get(4, 4)) << (32 * bank);
            }
            if offered & F_VERSION_1 == 0 {
                return Err(Error::Unsupported);
            }
            self.features = offered & (WANTED | F_VERSION_1);
            if self.features & F_VIRGL == 0 {
                self.features &= !F_CONTEXT_INIT;
            }
            for bank in 0..2 {
                self.set(8, 4, bank);
                self.set(12, 4, (self.features >> (32 * bank)) as u32);
            }
            self.set(0x14, 1, 11);
            if self.get(0x14, 1) & 8 == 0 {
                return Err(Error::Unsupported);
            }
            let (size, areas) = (self.bus.queue_size(), self.bus.queue_areas());
            for queue in [CONTROL, CURSOR] {
                self.set(0x16, 2, queue as u32);
                if self.get(0x18, 2) < u32::from(size) {
                    return Err(Error::Unsupported);
                }
                self.set(0x18, 2, size.into());
                let page = self.bus.dma_address() + (queue * QUEUE_PAGE) as u64;
                for (i, area) in areas.iter().enumerate() {
                    let address = page + area;
                    self.set(0x20 + 8 * i as u64, 4, address as u32);
                    self.set(0x24 + 8 * i as u64, 4, (address >> 32) as u32);
                }
                let at = u64::from(self.get(0x1e, 2)) * self.multiplier;
                if at.checked_add(2).is_none_or(|end| end > self.notify.len) {
                    return Err(Error::Unsupported);
                }
                self.notify_at[queue] = self.notify.offset + at;
                self.set(0x1c, 2, 1);
            }
            self.set(0x14, 1, 15);
            if self.get(0x14, 1) != 15 {
                return Err(Error::Unsupported);
            }
            Ok(())
        }

        fn get(&mut self, at: u64, width: u8) -> u32 {
            self.bus.read(self.common.bar, self.common.offset + at, width)
        }

        fn set(&mut self, at: u64, width: u8, value: u32) {
            self.bus.write(self.common.bar, self.common.offset + at, width, value);
        }

        /// True once the device acknowledges that no queue is live.
        pub fn reset(&mut self) -> bool {
            self.dead = true;
            self.set(0x14, 1, 0);
            let start = self.bus.now_ns();
            // The iteration bound covers a clock that stands still.
            for _ in 0..u32::MAX {
                if self.get(0x14, 1) == 0 {
                    return true;
                }
                if self.bus.now_ns().wrapping_sub(start) >= RESET_TIMEOUT_NS {
                    break;
                }
                self.bus.relax();
            }
            false
        }

        pub fn bus(&mut self) -> &mut B {
            &mut self.bus
        }

        pub fn features(&self) -> u64 {
            self.features
        }

        /// Sends the `len` request bytes already in the DMA area and waits for the answer.
        fn send(&mut self, queue: usize, len: usize, ok: u32, response: &mut [u8]) -> Result<(), Error> {
            if self.dead {
                return Err(Error::Dead);
            }
            let dma = self.bus.dma_address();
            self.bus.dma_write(RESPONSE_AT, &[0; HDR_LEN]);
            let head = self.bus.add_chain(queue, (dma + REQUEST_AT as u64, len as u32), (dma + RESPONSE_AT as u64, response.len() as u32));
            let Some(head) = head else { return Err(Error::TooLarge) };
            self.bus.write(self.notify.bar, self.notify_at[queue], 2, queue as u32);
            let start = self.bus.now_ns();
            let mut done = None;
            for _ in 0..u32::MAX {
                done = self.bus.pop_used(queue);
                if done.is_some() || self.bus.now_ns().wrapping_sub(start) >= COMMAND_TIMEOUT_NS {
                    break;
                }
                self.bus.relax();
            }
            let Some((used, written)) = done else {
                // The device still owns the buffers: take them back before anyone reuses them.
                self.reset();
                return Err(Error::Timeout);
            };
            let written = written as usize;
            if used != head || written < HDR_LEN || written > response.len() {
                self.reset();
                return Err(Error::BadResponse);
            }
            self.bus.dma_read(RESPONSE_AT, &mut response[..written]);
            match get(response, 0) {
                code if code == ok && written == response.len() => Ok(()),
                code @ 0x1200..=0x12ff => Err(Error::Device(code)),
                _ => Err(Error::BadResponse),
            }
        }

        fn command(&mut self, request: &[u8], ok: u32, response: &mut [u8]) -> Result<(), Error> {
            if self.dead {
                return Err(Error::Dead);
            }
            self.bus.dma_write(REQUEST_AT, request);
            self.send(CONTROL, request.len(), ok, response)
        }

        fn plain(&mut self, request: &[u8]) -> Result<(), Error> {
            self.command(request, RESP_OK_NODATA, &mut [0; HDR_LEN])
        }

        /// `header`, then `entries` in their wire form.
        fn with_entries(&mut self, header: &[u8], entries: &[MemEntry]) -> Result<(), Error> {
            if self.dead {
                return Err(Error::Dead);
            }
            let len = entries.len().checked_mul(16).and_then(|n| n.checked_add(header.len()));
            let Some(len) = len.filter(|&n| n <= REQUEST_BYTES) else { return Err(Error::TooLarge) };
            self.bus.dma_write(REQUEST_AT, header);
            for (i, entry) in entries.iter().enumerate() {
                let mut wire = [0; 16];
                wire[..8].copy_from_slice(&entry.addr.to_le_bytes());
                put(&mut wire, 8, entry.len);
                self.bus.dma_write(REQUEST_AT + header.len() + 16 * i, &wire);
            }
            self.send(CONTROL, len, RESP_OK_NODATA, &mut [0; HDR_LEN])
        }

        /// Scanout 0's preferred mode.
        pub fn display_info(&mut self) -> Result<DisplayInfo, Error> {
            let mut out = [0; 408];
            self.command(&header(GET_DISPLAY_INFO, 0, 0, 0, 0), RESP_OK_DISPLAY_INFO, &mut out)?;
            Ok(DisplayInfo { width: get(&out, 32), height: get(&out, 36), enabled: get(&out, 40) != 0 })
        }

        pub fn create_2d(&mut self, resource: u32, format: u32, width: u32, height: u32) -> Result<(), Error> {
            self.plain(&request::<40>(RESOURCE_CREATE_2D, 0, &[resource, format, width, height]))
        }

        pub fn attach_backing(&mut self, resource: u32, entries: &[MemEntry]) -> Result<(), Error> {
            let count = u32::try_from(entries.len()).map_err(|_| Error::TooLarge)?;
            self.with_entries(&request::<32>(RESOURCE_ATTACH_BACKING, 0, &[resource, count]), entries)
        }

        /// Shows `rect` of `resource` on scanout 0; resource 0 turns it off.
        pub fn set_scanout(&mut self, resource: u32, rect: Rect) -> Result<(), Error> {
            self.plain(&request::<48>(SET_SCANOUT, 0, &[rect.x, rect.y, rect.width, rect.height, 0, resource]))
        }

        /// Copies `rect` from the backing of a `stride_pixels` wide resource to the host.
        pub fn transfer_to_host_2d(&mut self, resource: u32, rect: Rect, stride_pixels: u32) -> Result<(), Error> {
            let offset = (u64::from(rect.y) * u64::from(stride_pixels) + u64::from(rect.x)) * 4;
            let words = [rect.x, rect.y, rect.width, rect.height, offset as u32, (offset >> 32) as u32, resource];
            self.plain(&request::<56>(TRANSFER_TO_HOST_2D, 0, &words))
        }

        pub fn flush(&mut self, resource: u32, rect: Rect) -> Result<(), Error> {
            self.plain(&request::<48>(RESOURCE_FLUSH, 0, &[rect.x, rect.y, rect.width, rect.height, resource]))
        }

        pub fn unref(&mut self, resource: u32) -> Result<(), Error> {
            self.plain(&request::<32>(RESOURCE_UNREF, 0, &[resource]))
        }

        /// Whether the device renders Venus: 3D, context types and the Venus capset.
        pub fn venus(&mut self) -> Result<bool, Error> {
            if self.features & (F_VIRGL | F_CONTEXT_INIT) != F_VIRGL | F_CONTEXT_INIT {
                return Ok(false);
            }
            let count = self.bus.read(self.device.bar, self.device.offset + 12, 4);
            // Capsets are few; a device naming more is not asked for them all.
            for index in 0..count.min(16) {
                let mut out = [0; 40];
                self.command(&request::<32>(GET_CAPSET_INFO, 0, &[index]), RESP_OK_CAPSET_INFO, &mut out)?;
                if get(&out, 24) == CAPSET_VENUS {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        pub fn ctx_create(&mut self, ctx: u32, capset: u32) -> Result<(), Error> {
            self.plain(&request::<96>(CTX_CREATE, ctx, &[0, capset]))
        }

        pub fn ctx_destroy(&mut self, ctx: u32) -> Result<(), Error> {
            self.plain(&header(CTX_DESTROY, 0, 0, ctx, 0))
        }

        pub fn ctx_attach_resource(&mut self, ctx: u32, resource: u32) -> Result<(), Error> {
            self.plain(&request::<32>(CTX_ATTACH_RESOURCE, ctx, &[resource]))
        }

        pub fn create_blob(&mut self, ctx: u32, resource: u32, mem: u32, flags: u32, blob: u64, size: u64, entries: &[MemEntry]) -> Result<(), Error> {
            let count = u32::try_from(entries.len()).map_err(|_| Error::TooLarge)?;
            let words = [resource, mem, flags, count, blob as u32, (blob >> 32) as u32, size as u32, (size >> 32) as u32];
            self.with_entries(&request::<56>(RESOURCE_CREATE_BLOB, ctx, &words), entries)
        }

        /// Maps a host blob at `offset` of the host-visible aperture. Returns its cache mode.
        pub fn map_blob(&mut self, resource: u32, offset: u64) -> Result<u32, Error> {
            let mut out = [0; 32];
            let words = [resource, 0, offset as u32, (offset >> 32) as u32];
            self.command(&request::<40>(RESOURCE_MAP_BLOB, 0, &words), RESP_OK_MAP_INFO, &mut out)?;
            Ok(get(&out, 24) & 15)
        }

        pub fn unmap_blob(&mut self, resource: u32) -> Result<(), Error> {
            self.plain(&request::<32>(RESOURCE_UNMAP_BLOB, 0, &[resource]))
        }

        fn shm_word(&mut self, offset: u64) -> Result<Region, Error> {
            let shm = self.shm.ok_or(Error::Unsupported)?;
            if offset % 4 != 0 || offset.checked_add(4).is_none_or(|end| end > shm.len) || !self.bus.map_bar(shm.bar) {
                return Err(Error::Unsupported);
            }
            Ok(Region { offset: shm.offset + offset, ..shm })
        }

        /// A word of a mapped blob.
        pub fn shm_read32(&mut self, offset: u64) -> Result<u32, Error> {
            let at = self.shm_word(offset)?;
            Ok(self.bus.read(at.bar, at.offset, 4))
        }

        pub fn shm_write32(&mut self, offset: u64, value: u32) -> Result<(), Error> {
            let at = self.shm_word(offset)?;
            self.bus.write(at.bar, at.offset, 4, value);
            Ok(())
        }

        /// Sends a context's command stream and returns once the host has retired its fence.
        pub fn submit_3d(&mut self, ctx: u32, stream: &[u8]) -> Result<(), Error> {
            if self.dead {
                return Err(Error::Dead);
            }
            if stream.len() > REQUEST_BYTES - 32 {
                return Err(Error::TooLarge);
            }
            self.fence += 1;
            let flags = if self.features & F_CONTEXT_INIT != 0 { FLAG_FENCE | FLAG_RING_IDX } else { FLAG_FENCE };
            let mut head = [0; 32];
            head[..HDR_LEN].copy_from_slice(&header(SUBMIT_3D, flags, self.fence, ctx, 0));
            put(&mut head, 24, stream.len() as u32);
            self.bus.dma_write(REQUEST_AT, &head);
            self.bus.dma_write(REQUEST_AT + 32, stream);
            let mut out = [0; HDR_LEN];
            self.send(CONTROL, 32 + stream.len(), RESP_OK_NODATA, &mut out)?;
            let mut fence = [0; 8];
            fence.copy_from_slice(&out[8..16]);
            if get(&out, 4) & FLAG_FENCE == 0 || u64::from_le_bytes(fence) != self.fence {
                return Err(Error::BadResponse);
            }
            Ok(())
        }

        /// Places a 64x64 resource as the cursor of scanout 0 (`resource` 0 hides it), or
        /// with `None` only moves it.
        pub fn cursor(&mut self, x: u32, y: u32, image: Option<(u32, u32, u32)>) -> Result<(), Error> {
            if self.dead {
                return Err(Error::Dead);
            }
            let kind = if image.is_some() { UPDATE_CURSOR } else { MOVE_CURSOR };
            let (resource, hot_x, hot_y) = image.unwrap_or_default();
            self.bus.dma_write(REQUEST_AT, &request::<56>(kind, 0, &[0, x, y, 0, resource, hot_x, hot_y]));
            self.send(CURSOR, 56, RESP_OK_NODATA, &mut [0; HDR_LEN])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::gpu;

    #[test]
    fn gpu_requests_are_little_endian_at_their_specified_offsets() {
        let h = gpu::header(gpu::SUBMIT_3D, gpu::FLAG_FENCE | gpu::FLAG_RING_IDX, 0x0102_0304_0506_0708, 9, 5);
        assert_eq!(h, [7, 2, 0, 0, 3, 0, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1, 9, 0, 0, 0, 5, 0, 0, 0]);
        let r = gpu::request::<48>(gpu::SET_SCANOUT, 0, &[1, 2, 3, 4, 0, 7]);
        assert_eq!(&r[..4], &[3, 1, 0, 0]);
        assert_eq!(r[24..], [1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0]);
    }
}
