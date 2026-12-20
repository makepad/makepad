//! The mock display: head 0 with the raster the firmware set up, one window on it, and that
//! window's channel (Slice 6D); `mock_disp_aux` adds the other heads and their monitors.
//!
//! Like the rest of the mock it decides nothing from what it expects a driver to do. At boot
//! the window shows the firmware's surface (the linear framebuffer, in system memory). A
//! window channel starts with no image state at all: an `UPDATE` is taken only when every
//! state method was written since the channel was made and the values describe an image this
//! display can show (the raster's size in and out, a packed four-byte RGB format, a
//! surface that lies whole in memory, an opaque composition, no interlock). Anything else,
//! and any method the class does not have, stops the window channel and only it: the GPFIFO
//! channels, the engines and RM run on, and the screen keeps the last image it latched.
//!
//! An accepted `UPDATE` is latched at the next `vblank` (which the host calls at the refresh
//! rate and a test when it wants one), one a vblank: a second `UPDATE` holds the channel
//! until the first latched. At the latch the display writes the release value into the
//! semaphore the channel named and, when asked, posts the wake event.
//!
//! Each vblank the display hashes the picture it scans and keeps the hash when the picture
//! changed (`scans`): a gate reads there that no picture ever reached the screen that was
//! not a finished frame.

use crate::disp::*;
use crate::gsp_rpc::{le32, le64, put32, put64};
use crate::mock_disp_aux::{mock_edid, MockHead};
use crate::mock_hw::MockMem;
use crate::regs::*;
use crate::surface::{gob_offset, SurfaceLayout, GOB_BYTES, GOB_HEIGHT, GOB_WIDTH_BYTES, MAX_GOB_HEIGHT_LOG2};
use std::collections::VecDeque;

/// A class the display answers for (a GPU may list one the mock cannot make).
pub fn is_disp_class(class: u32) -> bool {
    matches!(class, NV01_EVENT | NV04_DISPLAY_COMMON | NVCC7B_WINDOW_IMM_CHANNEL_DMA | NVC770_DISPLAY) || DISP_CLASS_SETS.iter().any(|s| [s.root, s.caps, s.core, s.window].contains(&class))
}

/// A BAR0 offset the display decodes: the display channels' user areas and the mock's
/// counters.
pub fn decodes(off: u32) -> bool {
    (MOCK_DISP_USER_BASE..MOCK_DISP_USER_BASE + 33 * MOCK_DISP_USER_STRIDE).contains(&off) || (MOCK_DISP_DIAG_OFFSET..MOCK_DISP_DIAG_OFFSET + MOCK_DISP_DIAG_LEN).contains(&off)
}

/// What the firmware left on the screen: the linear framebuffer at bus address `fb_phys`
/// (`pitch` bytes a row, `format` a `SET_PARAMS.FORMAT`), the raster and its rate, and the
/// window of head 0 that shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MockDispConfig {
    pub fb_phys: u64,
    /// The firmware address is a VRAM offset when true and a system bus address otherwise.
    pub fb_in_vram: bool,
    pub w: u32,
    pub h: u32,
    pub pitch: u32,
    pub format: u32,
    pub refresh_hz: u32,
    pub fw_window: u8,
}

impl MockDispConfig {
    fn fb_target(self) -> u32 {
        if self.fb_in_vram { SURFACE_TARGET_PHYSICAL_NVM } else { SURFACE_TARGET_PHYSICAL_PCI }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MockDispStats {
    /// `UPDATE`s the window channel took.
    pub flips_submitted: u64,
    /// Images the display latched.
    pub flips_latched: u64,
    pub vblanks: u64,
    /// The most images latched between two vblanks (the latch at the second one counted).
    pub max_latches_per_vblank: u32,
    /// The image on the screen is in VRAM.
    pub scanout_from_vram: bool,
    /// Times the window channel stopped on a method or an `UPDATE` it refused.
    pub win_exceptions: u32,
    /// Core channels a driver asked for. The mock has none to give.
    pub core_allocs: u32,
}

/// One picture the display scanned: its hash (`disp::picture_hash`), whether it came from
/// VRAM, and the vblank that first showed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MockScan {
    pub hash: u64,
    pub from_vram: bool,
    pub vblank: u64,
}

/// How many scans the display remembers; `scan_count` goes on past it.
pub const MOCK_SCAN_LOG: usize = 4096;

/// The base of the whole surface and the viewport origin within it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Image {
    target: u32,
    address: u64,
    pitch: u32,
    format: u32,
    layout: SurfaceLayout,
    origin: [u32; 2],
}

#[derive(Clone, Copy, Debug)]
struct Sem {
    target: u32,
    address: u64,
    wide: bool,
}

/// An `UPDATE` the channel took.
#[derive(Clone, Copy, Debug)]
struct Latch {
    image: Image,
    sem: Option<Sem>,
    release: u64,
    awaken: bool,
    /// `BEGIN_MODE_IMMEDIATE`: shown at once, not at the vblank.
    immediate: bool,
}

pub(crate) struct Win {
    pub(crate) handle: u32,
    ptr_mask: u32,
    pb: u64,
    pb_words: u32,
    put: u32,
    get: u32,
    stopped: bool,
    /// The value of each `WINDOW_STATE_METHODS` row, once it was written.
    state: [Option<u32>; WINDOW_STATE_METHODS.len()],
    pending: Option<Latch>,
}

enum Taken {
    Yes,
    /// The channel waits here until the pending image latched.
    Hold,
    No(String),
}

pub struct MockDisp {
    pub config: MockDispConfig,
    pub stats: MockDispStats,
    pub refuse_window: bool,
    pub hold_latch: bool,
    /// The last thing the display refused.
    pub last_error: Option<String>,
    /// Wake events to post (their bodies), which `MockBlackwell` takes after each call.
    pub events: Vec<Vec<u8>>,
    armed: Image,
    pub(crate) win: Option<Win>,
    /// The wake event's object and its notifier index.
    event: Option<(u32, u32)>,
    /// The display objects RM holds: `(handle, class)`.
    objects: Vec<(u32, u32)>,
    latches_since_vblank: u32,
    scans: VecDeque<MockScan>,
    scan_count: u64,
    scan_index: u32,
    /// Head 0 first (its channel is the fields above); the others carry their own (`mock_disp_aux`).
    pub heads: Vec<MockHead>,
}

fn mem_read(mem: &dyn MockMem, target: u32, address: u64, dst: &mut [u8]) -> bool {
    match target {
        SURFACE_TARGET_PHYSICAL_NVM => mem.vram_read(address, dst),
        SURFACE_TARGET_PHYSICAL_PCI | SURFACE_TARGET_PHYSICAL_PCI_COHERENT => mem.sys_read(address, dst),
        _ => false,
    }
}

fn mem_write(mem: &dyn MockMem, target: u32, address: u64, src: &[u8]) -> bool {
    match target {
        SURFACE_TARGET_PHYSICAL_NVM => mem.vram_write(address, src),
        SURFACE_TARGET_PHYSICAL_PCI | SURFACE_TARGET_PHYSICAL_PCI_COHERENT => mem.sys_write(address, src),
        _ => false,
    }
}

impl MockDisp {
    /// The display as the firmware left it: its surface on the screen, no channel.
    pub fn new(config: MockDispConfig) -> MockDisp {
        assert!(is_packed_rgb32(config.format) && config.w > 0 && config.h > 0 && config.pitch >= 4 * config.w && config.refresh_hz > 0, "mock display: a packed RGB raster");
        MockDisp {
            config,
            stats: MockDispStats { scanout_from_vram: config.fb_in_vram, ..MockDispStats::default() },
            refuse_window: false,
            hold_latch: false,
            last_error: None,
            events: Vec::new(),
            armed: Image { target: config.fb_target(), address: config.fb_phys, pitch: config.pitch, format: config.format, layout: SurfaceLayout::Pitch, origin: [0; 2] },
            win: None,
            event: None,
            objects: Vec::new(),
            latches_since_vblank: 0,
            scans: VecDeque::new(),
            scan_count: 0,
            scan_index: 0,
            heads: vec![MockHead::new(config, 1, mock_edid(&config, b"MKP HEAD 0"), None)],
        }
    }

    /// Drops what RM no longer holds (`live`: the handle is an RM object). A window channel
    /// that goes takes its pending image with it; the screen keeps what it latched last.
    pub fn sync(&mut self, live: &dyn Fn(u32) -> bool) {
        self.objects.retain(|&(h, _)| live(h));
        if self.win.as_ref().is_some_and(|w| !live(w.handle)) {
            self.win = None;
        }
        if self.event.is_some_and(|(h, _)| !live(h)) {
            self.event = None;
        }
        self.subs_mut().for_each(|s| s.sync(live));
    }

    /// The classes of the display objects RM holds, in order.
    pub fn object_classes(&self) -> Vec<u32> {
        let mut c: Vec<u32> = self.objects.iter().map(|&(_, class)| class).collect();
        c.extend(self.heads.iter().filter_map(|h| h.sub.as_ref()).flat_map(|s| s.object_classes()));
        c.sort_unstable();
        c
    }

    /// The window channel's `(PUT, GET)` in words, while there is one.
    pub fn window_put_get(&self) -> Option<(u32, u32)> {
        self.win.as_ref().map(|w| (w.put, w.get))
    }

    /// The bus or VRAM address of the image on the screen and of the one waiting for the
    /// vblank, with whether each is in VRAM.
    pub fn armed_and_pending(&self) -> ((bool, u64), Option<(bool, u64)>) {
        let at = |i: &Image| (i.target == SURFACE_TARGET_PHYSICAL_NVM, i.address);
        (at(&self.armed), self.win.as_ref().and_then(|w| w.pending.as_ref()).map(|l| at(&l.image)))
    }

    pub fn scans(&self) -> impl Iterator<Item = &MockScan> {
        self.scans.iter()
    }

    // --- RM ---

    /// A display object for RM: its reply, or the status it is refused with.
    pub fn rm_alloc(&mut self, mem: &dyn MockMem, h: u32, parent_class: u32, class: u32, params: &[u8]) -> Result<Option<Vec<u8>>, u32> {
        if let Some(taken) = self.rm_alloc_extra(mem, h, parent_class, class, params) { return taken }
        let has = |objects: &[(u32, u32)], f: &dyn Fn(u32) -> bool| objects.iter().any(|&(_, c)| f(c));
        let root_set = DISP_CLASS_SETS.iter().find(|s| s.root == parent_class);
        let out = if class == NV04_DISPLAY_COMMON {
            if parent_class != NV01_DEVICE_0 || has(&self.objects, &|c| c == NV04_DISPLAY_COMMON) {
                return Err(NV_ERR_INVALID_STATE);
            }
            None
        } else if DISP_CLASS_SETS.iter().any(|s| s.root == class) {
            if parent_class != NV01_DEVICE_0 || params.len() < 12 {
                return Err(NV_ERR_INVALID_ARGUMENT);
            }
            if has(&self.objects, &|c| DISP_CLASS_SETS.iter().any(|s| s.root == c)) {
                return Err(NV_ERR_INVALID_STATE);
            }
            // A head and an output for each `MockHead`, no DSI.
            let (mut r, n) = (Vec::new(), self.heads.len() as u32);
            for n in [n, n, 0] {
                put32(&mut r, n);
            }
            Some(r)
        } else if let Some(set) = DISP_CLASS_SETS.iter().find(|s| s.window == class) {
            let layout = ABI_PROFILE_MOCK.disp_window_layout;
            if root_set.map(|s| s.window) != Some(class) || params.len() != layout.bytes || le32(params, layout.version) != ABI_PROFILE_MOCK.disp_window_alloc_rev {
                return Err(NV_ERR_INVALID_ARGUMENT);
            }
            // This head has the one window the firmware shows its surface through.
            if self.refuse_window || le32(params, layout.window) != u32::from(self.config.fw_window) || self.win.is_some() {
                return Err(NV_ERR_INVALID_STATE);
            }
            let (pb, bytes) = (le64(params, layout.push_address), le32(params, layout.push_bytes));
            let mut probe = [0u8; 4];
            if bytes < 64 || bytes % 4 != 0 || pb % 4 != 0 || !mem.sys_read(pb, &mut probe) || !pb.checked_add(u64::from(bytes) - 4).is_some_and(|end| mem.sys_read(end, &mut probe)) {
                return Err(NV_ERR_INVALID_ARGUMENT);
            }
            let ptr_mask = (1u32 << set.put_ptr_bits) - 1;
            self.win = Some(Win { handle: h, ptr_mask, pb, pb_words: (bytes / 4).min(ptr_mask + 1), put: 0, get: 0, stopped: false, state: [None; WINDOW_STATE_METHODS.len()], pending: None });
            None
        } else if class == NV01_EVENT {
            let window = self.win.as_ref().map(|w| w.handle);
            if root_set.is_none() || params.len() < EVENT_ALLOC_LEN || window != Some(le32(params, 4)) || le32(params, 8) != NV01_EVENT || self.event.is_some() {
                return Err(NV_ERR_INVALID_ARGUMENT);
            }
            self.event = Some((h, le32(params, 12)));
            None
        } else {
            if DISP_CLASS_SETS.iter().any(|s| s.core == class) {
                self.stats.core_allocs += 1;
            }
            self.last_error = Some(format!("display class {class:#x}: the mock has no such object"));
            return Err(NV_ERR_NOT_SUPPORTED);
        };
        self.objects.push((h, class));
        Ok(out)
    }

    /// `MOCK_DISP_CTRL_FW_SCANOUT` on an object of class `class`: what the firmware set up on
    /// the head asked for.
    pub fn rm_fw_scanout(&self, class: Option<u32>, params: &[u8]) -> (u32, Option<Vec<u8>>) {
        if class != Some(NV04_DISPLAY_COMMON) {
            return (NV_ERR_INVALID_OBJECT_HANDLE, None);
        }
        let head = if params.len() < FwScanout::LEN { usize::MAX } else { le32(params, 0) as usize };
        let Some(c) = self.heads.get(head).filter(|h| h.connected).map(|h| h.config) else {
            return (NV_ERR_INVALID_ARGUMENT, None);
        };
        let fw = FwScanout { head: head as u32, window: u32::from(c.fw_window), w: c.w, h: c.h, format: c.format, pitch: c.pitch, target: c.fb_target(), address: c.fb_phys, refresh_hz: c.refresh_hz };
        (NV_OK, Some(fw.to_bytes()))
    }

    // --- BAR0 ---

    /// The window whose user area holds `off`, when it is the one with a channel.
    pub(crate) fn user_reg(&self, off: u32) -> Option<u32> {
        let rel = off.checked_sub(MOCK_DISP_USER_BASE)?;
        (self.win.is_some() && rel / MOCK_DISP_USER_STRIDE == 1 + u32::from(self.config.fw_window)).then_some(rel % MOCK_DISP_USER_STRIDE)
    }

    pub fn bar0_read32(&mut self, off: u32) -> u32 {
        if let Some(s) = self.sub_for_user(off) { return s.bar0_read32(off) }
        if let Some(reg) = self.user_reg(off) {
            let Some(w) = &self.win else { return 0 };
            return match reg {
                NVCC7E_PUT => w.put,
                NVCC7E_GET => w.get,
                r if ABI_PROFILE_MOCK.disp_window_stopped == Some(r) => u32::from(w.stopped),
                _ => 0,
            };
        }
        let Some(reg) = off.checked_sub(MOCK_DISP_DIAG_OFFSET) else { return 0 };
        let scan = u64::from(self.scan_index).checked_sub(self.scan_count - self.scans.len() as u64).and_then(|i| self.scans.get(i as usize));
        match reg {
            0 => MOCK_DISP_DIAG_MAGIC,
            MOCK_DISP_DIAG_FLIPS_SUBMITTED => self.stats.flips_submitted as u32,
            MOCK_DISP_DIAG_FLIPS_LATCHED => self.stats.flips_latched as u32,
            MOCK_DISP_DIAG_VBLANKS => self.stats.vblanks as u32,
            MOCK_DISP_DIAG_MAX_LATCHES_PER_VBLANK => self.stats.max_latches_per_vblank,
            MOCK_DISP_DIAG_SCANOUT_FROM_VRAM => u32::from(self.stats.scanout_from_vram),
            MOCK_DISP_DIAG_WIN_EXCEPTIONS => self.stats.win_exceptions,
            MOCK_DISP_DIAG_SCAN_COUNT => self.scan_count as u32,
            MOCK_DISP_DIAG_SCAN_INDEX => self.scan_index,
            MOCK_DISP_DIAG_SCAN_HASH_LO => scan.map_or(0, |s| s.hash as u32),
            MOCK_DISP_DIAG_SCAN_HASH_HI => scan.map_or(0, |s| (s.hash >> 32) as u32),
            MOCK_DISP_DIAG_SCAN_FROM_VRAM => scan.map_or(0, |s| u32::from(s.from_vram)),
            MOCK_DISP_DIAG_SCAN_VBLANK => scan.map_or(0, |s| s.vblank as u32),
            MOCK_DISP_DIAG_OBJECTS => self.objects.len() as u32,
            MOCK_DISP_DIAG_CORE_ALLOCS => self.stats.core_allocs,
            _ => 0,
        }
    }

    pub fn bar0_write32(&mut self, off: u32, val: u32, mem: &dyn MockMem) {
        if let Some(s) = self.sub_for_user(off) { s.bar0_write32(off, val, mem); return self.gather_sub_events() }
        if let Some(reg) = self.user_reg(off) {
            if reg == NVCC7E_PUT {
                if let Some(w) = self.win.as_mut() {
                    w.put = (val & w.ptr_mask) * ABI_PROFILE_MOCK.disp_put_unit / 4;
                }
                self.run(mem);
            }
        } else if off == MOCK_DISP_DIAG_OFFSET + MOCK_DISP_DIAG_SCAN_INDEX {
            self.scan_index = val;
        }
    }

    // --- The window channel ---

    fn stop(&mut self, why: String) {
        if let Some(w) = self.win.as_mut() {
            w.stopped = true;
        }
        self.stats.win_exceptions += 1;
        self.last_error = Some(format!("window channel stopped: {why}"));
    }

    /// Takes methods from `GET` up to `PUT`, until the channel holds or stops.
    fn run(&mut self, mem: &dyn MockMem) {
        loop {
            let Some(w) = self.win.as_ref() else { return };
            if w.stopped || w.get == w.put {
                return;
            }
            let (pb, pb_words, get, put) = (w.pb, w.pb_words, w.get, w.put);
            if put >= pb_words {
                return self.stop(format!("PUT {put} is outside the pushbuffer"));
            }
            let word = |i: u32| {
                let mut b = [0u8; 4];
                mem.sys_read(pb + 4 * u64::from(i), &mut b).then(|| u32::from_le_bytes(b))
            };
            let Some(header) = word(get) else { return self.stop("the pushbuffer cannot be read".into()) };
            let (opcode, count, offset) = decode_disp_header(header);
            if opcode == DISP_OPCODE_JUMP {
                if offset / 4 > put || get <= put || header != disp_jump(offset / 4) {
                    return self.stop(format!("invalid ring jump from {get} to {} with PUT {put}", offset / 4));
                }
                if let Some(w) = self.win.as_mut() {
                    w.get = offset / 4;
                }
                continue;
            }
            // 0: methods at rising offsets; 2: all at one offset.
            if opcode != DISP_OPCODE_METHOD && opcode != 2 {
                return self.stop(format!("pushbuffer opcode {opcode}"));
            }
            if header != (opcode << 29 | disp_header(count, offset)) {
                return self.stop(format!("reserved bits in method header {header:#x}"));
            }
            let end = get + 1 + count;
            if end > pb_words {
                return self.stop("a method's data runs past the pushbuffer".into());
            }
            if get < put && end > put {
                return; // its data is not all there yet
            }
            for i in 0..count {
                let Some(data) = word(get + 1 + i) else { return self.stop("the pushbuffer cannot be read".into()) };
                let at = if opcode == DISP_OPCODE_METHOD { offset + 4 * i } else { offset };
                match self.method(at, data, mem) {
                    Taken::Yes => {}
                    Taken::Hold => return,
                    Taken::No(why) => return self.stop(why),
                }
            }
            if let Some(w) = self.win.as_mut() {
                w.get = end % pb_words;
            }
        }
    }

    fn method(&mut self, offset: u32, data: u32, mem: &dyn MockMem) -> Taken {
        let Some(w) = self.win.as_mut() else { return Taken::Yes };
        if let Some(row) = WINDOW_STATE_METHODS.iter().position(|&m| m == offset) {
            w.state[row] = Some(data);
            return Taken::Yes;
        }
        match offset {
            NVCC7E_GET_LINE => Taken::Yes,
            NVCC7E_UPDATE => {
                if w.pending.is_some() {
                    return Taken::Hold;
                }
                let state = w.state;
                match self.latch_of(&state, data, mem) {
                    Ok(latch) => {
                        self.stats.flips_submitted += 1;
                        if latch.immediate {
                            self.latch(latch, mem);
                            self.latches_since_vblank += 1;
                        } else if let Some(w) = self.win.as_mut() {
                            w.pending = Some(latch);
                        }
                        Taken::Yes
                    }
                    Err(why) => Taken::No(format!("UPDATE refused: {why}")),
                }
            }
            _ => Taken::No(format!("no method at {offset:#x}")),
        }
    }

    /// What an `UPDATE` with the channel's state would show, or why the display cannot show
    /// it. Nothing has a default: a row never written refuses the update.
    fn latch_of(&self, state: &[Option<u32>; WINDOW_STATE_METHODS.len()], update: u32, mem: &dyn MockMem) -> Result<Latch, String> {
        for (row, value) in state.iter().enumerate() {
            if value.is_none() {
                return Err(format!("method {:#x} was never written", WINDOW_STATE_METHODS[row]));
            }
        }
        let v = |method: u32| WINDOW_STATE_METHODS.iter().position(|&m| m == method).and_then(|row| state[row]).expect("validated window-state method");
        let c = &self.config;
        if update != 0 {
            return Err(format!("flags {update:#x} (an interlock or a lock pin) are not modelled"));
        }
        if v(NVCC7E_SET_INTERLOCK_FLAGS) != 0 || v(NVCC7E_SET_WINDOW_INTERLOCK_FLAGS) != 0 {
            return Err("interlocked with a channel that is not there".into());
        }
        let params = v(NVCC7E_SET_PARAMS);
        if !same_rgb_order(params, c.format) {
            return Err(format!("SET_PARAMS {params:#x} is not a plain packed four-byte RGB format"));
        }
        let raster = c.h << 16 | c.w;
        if v(NVCC7E_SET_SIZE_IN) != raster || v(NVCC7E_SET_SIZE_OUT) != raster {
            return Err(format!("SIZE_IN {:#x} and SIZE_OUT {:#x} are not the raster {raster:#x}", v(NVCC7E_SET_SIZE_IN), v(NVCC7E_SET_SIZE_OUT)));
        }
        let (size, point) = (v(NVCC7E_SET_SIZE), v(NVCC7E_SET_POINT_IN_0));
        let (sw, sh, px, py) = (size & 0xFFFF, size >> 16, point & 0xFFFF, point >> 16);
        if px + c.w > sw || py + c.h > sh {
            return Err("the viewport leaves the surface".into());
        }
        let planar = v(NVCC7E_SET_PLANAR_STORAGE_0);
        let pitch = (planar & WINDOW_PITCH_MAX) * ABI_PROFILE_MOCK.disp_pitch_unit;
        if planar & !WINDOW_PITCH_MAX != 0 || pitch < 4 * sw {
            return Err(format!("a pitch of {pitch} bytes for {sw} texels"));
        }
        let lo = v(NVCC7E_SET_SURFACE_ADDRESS_LO_ISO_0);
        if lo & SURFACE_ENABLE == 0 {
            return Err("the image is disabled".into());
        }
        let storage = v(NVCC7E_SET_STORAGE);
        let layout = match lo & SURFACE_KIND_BLOCKLINEAR {
            0 if storage == 0 => SurfaceLayout::Pitch,
            0 => return Err("a block height on a pitch surface".into()),
            _ if storage <= u32::from(MAX_GOB_HEIGHT_LOG2) => SurfaceLayout::BlockLinear { gob_height_log2: storage as u8 },
            _ => return Err("an invalid block height".into()),
        };
        let (target, base) = (lo >> 2 & 3, u64::from(v(NVCC7E_SET_SURFACE_ADDRESS_HI_ISO_0)) << 32 | u64::from(lo & !0xF));
        // The whole surface lies in the memory its target names.
        let mut probe = [0u8; 4];
        if target != SURFACE_TARGET_PHYSICAL_NVM && !(target == SURFACE_TARGET_PHYSICAL_PCI && layout == SurfaceLayout::Pitch && base == c.fb_phys && pitch == c.pitch && size == raster && point == 0) {
            return Err("only a VRAM image or the original firmware framebuffer can be armed".into());
        }
        let last = base.checked_add(layout.byte_len(pitch, sh) - 4).ok_or("surface address overflow")?;
        if !mem_read(mem, target, base, &mut probe) || !mem_read(mem, target, last, &mut probe) {
            return Err(format!("the surface at {base:#x} (target {target}) is not all in memory"));
        }
        let (control, alpha, select) = (v(NVCC7E_SET_COMPOSITION_CONTROL), v(NVCC7E_SET_COMPOSITION_CONSTANT_ALPHA), v(NVCC7E_SET_COMPOSITION_FACTOR_SELECT));
        if [control, alpha, select] != ABI_PROFILE_MOCK.disp_opaque_composition {
            return Err("a composition that is not the opaque window alone".into());
        }
        let present = v(NVCC7E_SET_PRESENT_CONTROL);
        let immediate = match present {
            PRESENT_CONTROL_VSYNC => false,
            0x10 => true,
            _ => return Err(format!("SET_PRESENT_CONTROL {present:#x} is not modelled")),
        };
        let sem_control = v(NVCC7E_SET_SEMAPHORE_CONTROL);
        if sem_control & SEMAPHORE_CONTROL_SKIP_ACQ == 0 {
            return Err("a semaphore acquire is not modelled".into());
        }
        if sem_control & !(SEMAPHORE_CONTROL_SKIP_ACQ | SEMAPHORE_CONTROL_REL_MODE_WRITE_AWAKEN | SEMAPHORE_CONTROL_PAYLOAD_64BIT) != 0 {
            return Err(format!("unmodelled semaphore flags {sem_control:#x}"));
        }
        let sem_lo = v(NVCC7E_SET_SURFACE_ADDRESS_LO_SEMAPHORE);
        let sem = if sem_lo & SURFACE_ENABLE != 0 {
            let sem = Sem { target: sem_lo >> 2 & 3, address: u64::from(v(NVCC7E_SET_SURFACE_ADDRESS_HI_SEMAPHORE)) << 32 | u64::from(sem_lo & !0xF), wide: sem_control & SEMAPHORE_CONTROL_PAYLOAD_64BIT != 0 };
            let mut probe = [0u8; 8];
            if !mem_read(mem, sem.target, sem.address, &mut probe) {
                return Err(format!("the semaphore at {:#x} (target {}) is not in memory", sem.address, sem.target));
            }
            Some(sem)
        } else {
            None
        };
        let image = Image { target, address: base, pitch, format: params & 0xFF, layout, origin: [px, py] };
        let release = u64::from(v(NVCC7E_SET_SEMAPHORE_RELEASE_HI)) << 32 | u64::from(v(NVCC7E_SET_SEMAPHORE_RELEASE));
        Ok(Latch { image, sem, release, awaken: sem_control & SEMAPHORE_CONTROL_REL_MODE_WRITE_AWAKEN != 0, immediate })
    }

    /// The image reaches the screen: the semaphore gets its release value, the event goes out.
    fn latch(&mut self, l: Latch, mem: &dyn MockMem) {
        self.armed = l.image;
        self.stats.flips_latched += 1;
        self.stats.scanout_from_vram = l.image.target == SURFACE_TARGET_PHYSICAL_NVM;
        if let Some(sem) = l.sem {
            let ok = if sem.wide {
                mem.release64(sem.target == SURFACE_TARGET_PHYSICAL_NVM, sem.address, l.release)
            } else {
                mem_write(mem, sem.target, sem.address, &(l.release as u32).to_le_bytes())
            };
            if !ok {
                self.last_error = Some(format!("the semaphore at {:#x} is gone", sem.address));
            }
        }
        if let (true, Some((_, notify))) = (l.awaken, self.event) {
            let mut body = Vec::new();
            put32(&mut body, notify);
            put32(&mut body, u32::from(self.config.fw_window));
            put64(&mut body, l.release);
            self.events.push(body);
        }
    }

    /// One vertical blank: the pending image is latched, the picture on the screen scanned,
    /// and a channel that waited for the latch goes on.
    pub fn vblank(&mut self, mem: &dyn MockMem) {
        self.stats.vblanks += 1;
        let mut latches = std::mem::take(&mut self.latches_since_vblank);
        self.vblank_extra_heads(mem);
        if let Some(l) = self.win.as_mut().filter(|_| !self.hold_latch && self.heads[0].connected).and_then(|w| w.pending.take()) {
            self.latch(l, mem);
            latches += 1;
        }
        self.stats.max_latches_per_vblank = self.stats.max_latches_per_vblank.max(latches);
        let scan = MockScan { hash: self.scanout(mem).map_or(0, |p| picture_hash(&p)), from_vram: self.armed.target == SURFACE_TARGET_PHYSICAL_NVM, vblank: self.stats.vblanks };
        if self.scans.back().is_none_or(|s| (s.hash, s.from_vram) != (scan.hash, scan.from_vram)) {
            if self.scans.len() == MOCK_SCAN_LOG {
                self.scans.pop_front();
            }
            self.scans.push_back(scan);
            self.scan_count += 1;
        }
        self.run(mem);
    }

    /// The picture on the screen now: the raster's rows without padding, four bytes a texel
    /// as blue, green, red and 0xFF (what the head sends does not depend on the image's
    /// component order or on its unused byte). None when the image's memory is gone.
    pub fn scanout(&self, mem: &dyn MockMem) -> Option<Vec<u8>> {
        let (c, image) = (&self.config, &self.armed);
        let row_bytes = 4 * c.w as usize;
        let mut out = vec![0u8; row_bytes * c.h as usize];
        let [px, py] = image.origin;
        let address = |xb, y| image.address + image.layout.texel_offset(xb / 4, y, image.pitch, 4);
        match image.layout {
            SurfaceLayout::Pitch => {
                for (y, row) in out.chunks_exact_mut(row_bytes).enumerate() {
                    if !mem_read(mem, image.target, address(4 * px, py + y as u32), row) {
                        return None;
                    }
                }
            }
            SurfaceLayout::BlockLinear { .. } => {
                // Read each GOB once, even for an unaligned viewport.
                let mut gob = [0; GOB_BYTES as usize];
                let (left, right, bottom) = (4 * px, 4 * (px + c.w), py + c.h);
                for gy in (py / GOB_HEIGHT * GOB_HEIGHT..bottom).step_by(GOB_HEIGHT as usize) {
                    for gx in (left / GOB_WIDTH_BYTES * GOB_WIDTH_BYTES..right).step_by(GOB_WIDTH_BYTES as usize) {
                        if !mem_read(mem, image.target, address(gx, gy), &mut gob) { return None }
                        for y in gy.max(py)..(gy + GOB_HEIGHT).min(bottom) {
                            let mut x = gx.max(left);
                            let end = (gx + GOB_WIDTH_BYTES).min(right);
                            while x < end {
                                let src = gob_offset(x - gx, y - gy) as usize;
                                let dst = (y - py) as usize * row_bytes + (x - left) as usize;
                                let n = (16 - x % 16).min(end - x) as usize;
                                out[dst..dst + n].copy_from_slice(&gob[src..src + n]);
                                x += n as u32;
                            }
                        }
                    }
                }
            }
        }
        let swap = matches!(image.format, WINDOW_FORMAT_A8B8G8R8 | WINDOW_FORMAT_X8B8G8R8);
        for texel in out.chunks_exact_mut(4) {
            if swap { texel.swap(0, 2); }
            texel[3] = 0xFF;
        }
        Some(out)
    }
}

/// A Mock-Blackwell with a display on the simulated transport, for the driver's and the
/// mock's tests: a small raster, a linear framebuffer in system memory, vblanks on demand.
#[cfg(test)]
pub(crate) mod rig {
    use super::*;
    use crate::mock_hw::MockConfig;
    use crate::surface::{Surface3d, SurfaceFormat};
    use crate::transport::{DmaAlloc, NvTransport, SimNvTransport};
    use crate::{FirmwareMode, NvConfig, NvDevice, NvError, ScanoutState};
    use std::cell::{Cell, RefCell};

    pub const W: u32 = 64;
    pub const H: u32 = 32;
    pub const REFRESH_HZ: u32 = 50;
    pub const PERIOD_US: u64 = 1_000_000 / REFRESH_HZ as u64;
    /// Where the simulated machine puts its first DMA buffer, which is the framebuffer.
    const FB_PHYS: u64 = 0x1_0000_0000;
    const FB_PITCH: u32 = 4 * W;

    pub struct Rig {
        pub tx: SimNvTransport,
        fb: RefCell<Option<DmaAlloc>>,
        seed: Cell<u32>,
        fb_config: MockDispConfig,
    }

    /// Texels no two surfaces share: the surface's number in the top byte's place.
    fn pattern(seed: u32, pitch: u32) -> Vec<u8> {
        let mut v = vec![0u8; (pitch * H) as usize];
        for y in 0..H {
            for x in 0..W {
                let texel = seed << 20 | y << 8 | x;
                let at = (y * pitch + 4 * x) as usize;
                v[at..at + 4].copy_from_slice(&texel.to_le_bytes());
            }
        }
        v
    }

    impl Rig {
        /// A device whose firmware shows the framebuffer through window `fw_window` of head 0.
        pub fn new(fw_window: u8) -> Rig {
            Self::with_fb(fw_window, None)
        }

        pub fn with_fb(fw_window: u8, vram_at: Option<u64>) -> Rig {
            Self::with_vram(fw_window, vram_at, MockConfig::default().vram_size)
        }

        pub fn with_vram(fw_window: u8, vram_at: Option<u64>, vram_size: u64) -> Rig {
            let disp = MockDispConfig { fb_in_vram: vram_at.is_some(), fb_phys: vram_at.unwrap_or(FB_PHYS), w: W, h: H, pitch: FB_PITCH, format: WINDOW_FORMAT_X8R8G8B8, refresh_hz: REFRESH_HZ, fw_window };
            let tx = SimNvTransport::new(MockConfig { disp: Some(disp), vram_size, ..MockConfig::default() });
            let fb = tx.dma_alloc((FB_PITCH * H) as usize, 0).unwrap();
            assert_eq!(fb.dma, FB_PHYS, "the framebuffer is the machine's first DMA buffer");
            let rig = Rig { tx, fb: RefCell::new(Some(fb)), seed: Cell::new(1), fb_config: disp };
            rig.write_fb(&pattern(0xFB, FB_PITCH));
            rig
        }

        pub fn boot(&self) -> NvDevice<'_, SimNvTransport> {
            NvDevice::probe_and_boot_with(&self.tx, None, NvConfig::mock()).unwrap()
        }

        /// The mode a boot framebuffer of this machine describes (head 0, window 0).
        pub fn mode(&self) -> FirmwareMode {
            FirmwareMode { w: W, h: H, format: SurfaceFormat::Bgra8 }
        }

        pub fn write_fb(&self, bytes: &[u8]) {
            assert!(self.tx.with_hw(|_, mem| mem_write(mem, self.fb_config.fb_target(), self.fb_config.fb_phys, bytes)));
        }

        /// A screen-sized colour target in VRAM, filled with texels of its own.
        pub fn surface(&self, dev: &mut NvDevice<'_, SimNvTransport>) -> Surface3d {
            let ptr = dev.alloc_vram(Surface3d::color_bytes(W, H, SurfaceFormat::Bgra8), 4096).unwrap();
            let s = Surface3d::color(ptr, W, H, SurfaceFormat::Bgra8).unwrap();
            self.fill(dev, &s);
            s
        }

        /// New texels in `s`, as a renderer's next frame would leave them.
        pub fn fill(&self, dev: &NvDevice<'_, SimNvTransport>, s: &Surface3d) {
            self.seed.set(self.seed.get() + 1);
            self.tx.bar1_write(dev.bar1_offset(s.ptr).unwrap(), &pattern(self.seed.get(), s.pitch)).unwrap();
        }

        /// Where `s` is in VRAM.
        pub fn vram_offset(&self, dev: &NvDevice<'_, SimNvTransport>, s: &Surface3d) -> u64 {
            dev.bar1_offset(s.ptr).unwrap()
        }

        fn rows(bytes: &[u8], pitch: u32) -> Vec<u8> {
            let mut out = Vec::new();
            for row in bytes.chunks(pitch as usize) {
                for texel in row[..4 * W as usize].chunks(4) {
                    out.extend([texel[0], texel[1], texel[2], 0xFF]);
                }
            }
            out
        }

        /// The picture in `s` as a head would send it.
        pub fn read_surface(&self, dev: &NvDevice<'_, SimNvTransport>, s: &Surface3d) -> Vec<u8> {
            let mut v = vec![0u8; s.byte_len() as usize];
            self.tx.bar1_read(dev.bar1_offset(s.ptr).unwrap(), &mut v).unwrap();
            let mut rows = Vec::new();
            for y in 0..H {
                for x in 0..W {
                    let i = s.texel_offset(x, y) as usize;
                    rows.extend([v[i], v[i + 1], v[i + 2], 0xFF]);
                }
            }
            rows
        }

        /// The picture in the linear framebuffer.
        pub fn fb_rows(&self) -> Vec<u8> {
            let mut v = vec![0u8; (FB_PITCH * H) as usize];
            assert!(self.tx.with_hw(|_, mem| mem_read(mem, self.fb_config.fb_target(), self.fb_config.fb_phys, &mut v)));
            Self::rows(&v, FB_PITCH)
        }

        /// The picture on the screen.
        pub fn scanout(&self) -> Vec<u8> {
            self.tx.with_hw(|hw, mem| hw.display().unwrap().scanout(mem)).expect("the screen's image is in memory")
        }

        pub fn stats(&self) -> MockDispStats {
            self.tx.with_hw(|hw, _| hw.display().unwrap().stats)
        }

        pub fn display<R>(&self, f: impl FnOnce(&mut MockDisp) -> R) -> R {
            self.tx.with_hw(|hw, _| f(&mut hw.display().unwrap()))
        }

        /// One vblank with the same MSI delivery as a device doorbell.
        pub fn vblank(&self) {
            self.tx.vblank();
        }

        /// The window channel's `PUT`, in words.
        pub fn window_put(&self) -> u32 {
            self.display(|d| d.window_put_get().unwrap().0)
        }

        /// The classes of the display objects RM holds.
        pub fn display_classes(&self) -> Vec<u32> {
            self.display(|d| d.object_classes())
        }

        /// `release_scanout` with the vblank its flip back waits for.
        pub fn release(&self, dev: &mut NvDevice<'_, SimNvTransport>) -> Result<bool, NvError> {
            if dev.scanout_state() == ScanoutState::Live {
                dev.mock_mut().unwrap().scanout.restore_flip(&self.tx)?;
                self.vblank();
            }
            dev.release_scanout()
        }

        /// Shuts the device down and checks that nothing of it is left.
        pub fn finish(&self, dev: NvDevice<'_, SimNvTransport>) {
            dev.shutdown().unwrap();
            assert_eq!(self.tx.with_hw(|hw, _| hw.rm_object_count()), 0, "every RM object is freed");
            if let Some(fb) = self.fb.borrow_mut().take() {
                self.tx.dma_free(fb);
            }
            assert_eq!(self.tx.live_dma_allocs(), 0, "every DMA buffer is back");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::rig::{self, Rig};
    use super::*;
    use crate::surface::{Surface3d, SwapChain};
    use crate::transport::NvTransport;
    use crate::{NvDevice, ScanoutState, SimNvTransport};

    fn image_of(rig: &Rig, dev: &NvDevice<'_, SimNvTransport>, s: &Surface3d) -> WindowImage {
        WindowImage { w: s.w, h: s.h, format: WINDOW_FORMAT_X8R8G8B8, pitch: s.pitch, layout: s.layout, target: SURFACE_TARGET_PHYSICAL_NVM, address: rig.vram_offset(dev, s) }
    }

    /// A channel's first flip to `s`, as words, releasing no semaphore.
    fn state_words(rig: &Rig, dev: &NvDevice<'_, SimNvTransport>, s: &Surface3d, seq: u64) -> Vec<u32> {
        with(&full_state_words(&ABI_PROFILE_MOCK, seq, &image_of(rig, dev, s), 0, false), NVCC7E_SET_SURFACE_ADDRESS_LO_SEMAPHORE, 0)
    }

    /// `words` with the data of method `offset` replaced.
    fn with(words: &[u32], offset: u32, data: u32) -> Vec<u32> {
        let mut w = words.to_vec();
        let at = w.chunks(2).position(|m| decode_disp_header(m[0]).2 == offset).unwrap();
        w[2 * at + 1] = data;
        w
    }

    /// A fresh window channel (the last one is given back first), with nothing written.
    fn fresh(rig: &Rig, dev: &mut NvDevice<'_, SimNvTransport>) {
        assert_eq!(rig.release(dev), Ok(true));
        dev.ensure_scanout(rig.mode()).unwrap();
    }

    #[test]
    fn mock_firmware_scanout_equals_linear_fb() {
        let rig = Rig::new(0);
        // Before any driver: the screen is the framebuffer, read from system memory.
        assert_eq!(rig.scanout(), rig.fb_rows());
        rig.vblank();
        let first = rig.display(|d| d.scans().copied().collect::<Vec<_>>());
        assert_eq!(first, vec![MockScan { hash: picture_hash(&rig.fb_rows()), from_vram: false, vblank: 1 }]);
        // What the firmware draws there shows with the next vblank; an unchanged picture adds no scan.
        let mut fb = vec![0u8; (4 * rig::W * rig::H) as usize];
        fb.chunks_mut(4).enumerate().for_each(|(i, t)| t.copy_from_slice(&(0x00C0_FFEE ^ i as u32).to_le_bytes()));
        rig.write_fb(&fb);
        rig.vblank();
        rig.vblank();
        assert_eq!(rig.scanout(), rig.fb_rows());
        let scans = rig.display(|d| d.scans().copied().collect::<Vec<_>>());
        assert_eq!(scans.len(), 2);
        assert_eq!(scans[1], MockScan { hash: picture_hash(&rig.fb_rows()), from_vram: false, vblank: 2 });
        assert_ne!(scans[0].hash, scans[1].hash);
        // Booting the driver and making the window channel changes nothing on the screen.
        let mut dev = rig.boot();
        assert_eq!(dev.info().disp.map(|s| s.window), Ok(NVCC7E_WINDOW_CHANNEL_DMA));
        dev.ensure_scanout_with_events(rig.mode(), true).unwrap();
        rig.vblank();
        assert_eq!((rig.scanout(), rig.stats().scanout_from_vram, rig.stats().flips_latched), (rig.fb_rows(), false, 0));
        // The counters as a guest reads them, and the scans by index.
        let read = |reg: u32| rig.tx.bar0_read32(MOCK_DISP_DIAG_OFFSET + reg);
        assert_eq!((read(0), read(MOCK_DISP_DIAG_VBLANKS), read(MOCK_DISP_DIAG_SCAN_COUNT), read(MOCK_DISP_DIAG_OBJECTS)), (MOCK_DISP_DIAG_MAGIC, 4, 2, 4));
        rig.tx.bar0_write32(MOCK_DISP_DIAG_OFFSET + MOCK_DISP_DIAG_SCAN_INDEX, 1);
        assert_eq!(u64::from(read(MOCK_DISP_DIAG_SCAN_HASH_HI)) << 32 | u64::from(read(MOCK_DISP_DIAG_SCAN_HASH_LO)), scans[1].hash);
        assert_eq!((read(MOCK_DISP_DIAG_SCAN_FROM_VRAM), read(MOCK_DISP_DIAG_SCAN_VBLANK)), (0, 2));
        // The first flip moves the screen to VRAM, and the flip back returns it.
        let a = rig.surface(&mut dev);
        dev.try_flip(&a).unwrap();
        assert_eq!(rig.scanout(), rig.fb_rows(), "not before the vblank");
        rig.vblank();
        assert_eq!((rig.scanout(), rig.stats().scanout_from_vram), (rig.read_surface(&dev, &a), true));
        assert_eq!(rig.release(&mut dev), Ok(true));
        assert_eq!((rig.scanout(), rig.stats().scanout_from_vram), (rig.fb_rows(), false));
        rig.finish(dev);
    }

    #[test]
    fn three_native_buffers_reach_the_window_and_restore_pitch_firmware() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let channel = dev.create_domain_channel().unwrap();
        let mut chain = dev.alloc_scanout_chain(channel, rig.mode()).unwrap();
        let [a, b, c] = *chain.buffers();
        let mut bytes = vec![0; a.byte_len() as usize];
        let mut raster = Vec::new();
        for y in 0..a.h {
            for x in 0..a.w {
                let at = a.texel_offset(x, y) as usize;
                let pixel = [x as u8, y as u8, (x ^ y) as u8, 255];
                bytes[at..at + 4].copy_from_slice(&pixel);
                raster.extend(pixel);
            }
        }
        rig.tx.bar1_write(rig.vram_offset(&dev, &a), &bytes).unwrap();
        let copy = dev.try_copy_scanout_on(channel, &a, &[b, c]).unwrap().unwrap();
        dev.wait_domain_fence(channel, copy, 5000).unwrap();
        for (fence, target) in [(1, a), (2, b), (3, c)] {
            assert_eq!(chain.acquire_back(dev.flip_completed()), Some(&target));
            chain.commit(fence).unwrap();
            assert!(chain.poll(fence));
            let seq = dev.try_flip(chain.front().unwrap()).unwrap().unwrap();
            chain.mark_read(seq + 1);
            rig.vblank();
            assert_eq!(rig.display(|d| d.armed.layout), target.layout);
            assert_eq!(rig.scanout(), raster);
        }
        assert_eq!(rig.window_put(), 2 * (WINDOW_STATE_METHODS.len() as u32 + 1) + 20);
        assert_eq!(rig.release(&mut dev), Ok(true));
        assert_eq!(rig.display(|d| d.armed.layout), SurfaceLayout::Pitch);
        assert_eq!(rig.scanout(), rig.fb_rows());
        dev.free_scanout_chain(channel, chain).unwrap();
        dev.release_domain_channel(channel).unwrap();
        rig.finish(dev);
    }

    #[test]
    fn mock_update_without_full_state_is_refused() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let a = rig.surface(&mut dev);
        let good = state_words(&rig, &dev, &a, 1);
        let mut exceptions = 0;
        let mut refused = |rig: &Rig, dev: &mut NvDevice<'_, SimNvTransport>, words: &[u32], what: &str| {
            dev.scanout_push_raw(words).unwrap();
            rig.vblank();
            exceptions += 1;
            assert_eq!((rig.stats().win_exceptions, rig.stats().flips_submitted, rig.stats().flips_latched), (exceptions, 0, 0), "{what}");
            assert_eq!(rig.scanout(), rig.fb_rows(), "{what}: the screen keeps the firmware's surface");
            fresh(rig, dev);
        };
        // A flip's ten words alone: a fresh channel has no state to inherit.
        let bare = flip_words(1, &image_of(&rig, &dev, &a));
        refused(&rig, &mut dev, &bare, "a bare flip");
        // Every row of the state is needed: each one left out refuses the update.
        for row in WINDOW_STATE_METHODS {
            let without: Vec<u32> = good.chunks(2).filter(|m| decode_disp_header(m[0]).2 != row).flatten().copied().collect();
            assert_eq!(without.len(), good.len() - 2);
            refused(&rig, &mut dev, &without, &format!("without method {row:#x}"));
        }
        // And every value is read: what this display cannot show is refused.
        let raster = rig::H << 16 | rig::W;
        let cases: [(&str, u32, u32); 12] = [
            ("SIZE_OUT is not the raster", NVCC7E_SET_SIZE_OUT, raster - 1),
            ("SIZE_IN is not the raster", NVCC7E_SET_SIZE_IN, (rig::H / 2) << 16 | rig::W),
            ("a surface smaller than the viewport", NVCC7E_SET_SIZE, (rig::H - 1) << 16 | rig::W),
            ("an interlock", NVCC7E_SET_INTERLOCK_FLAGS, 1),
            ("a window interlock", NVCC7E_SET_WINDOW_INTERLOCK_FLAGS, 1),
            ("a block height on a pitch surface", NVCC7E_SET_STORAGE, 1),
            ("a disabled image", NVCC7E_SET_SURFACE_ADDRESS_LO_ISO_0, lo_iso_word(rig.vram_offset(&dev, &a), SURFACE_TARGET_PHYSICAL_NVM, false) & !SURFACE_ENABLE),
            ("an image past the end of VRAM", NVCC7E_SET_SURFACE_ADDRESS_HI_ISO_0, 0x10),
            ("a format that is not packed RGB", NVCC7E_SET_PARAMS, 0xCA),
            ("a pitch too small for a row", NVCC7E_SET_PLANAR_STORAGE_0, 1),
            ("a blend with what lies below", NVCC7E_SET_COMPOSITION_FACTOR_SELECT, 0x0022_0111),
            ("a semaphore acquire", NVCC7E_SET_SEMAPHORE_CONTROL, SEMAPHORE_CONTROL_PAYLOAD_64BIT),
        ];
        for (what, method, data) in cases {
            refused(&rig, &mut dev, &with(&good, method, data), what);
        }
        let bl = with(&good, NVCC7E_SET_SURFACE_ADDRESS_LO_ISO_0, lo_iso_word(rig.vram_offset(&dev, &a), SURFACE_TARGET_PHYSICAL_NVM, true));
        refused(&rig, &mut dev, &with(&bl, NVCC7E_SET_STORAGE, 6), "unsupported block height");
        // An image at the very end of VRAM minus one row is out; the same words untouched are in.
        let vram = rig.tx.with_hw(|hw, _| hw.config.vram_size);
        let edge = vram - a.byte_len() + 256;
        refused(&rig, &mut dev, &with(&with(&good, NVCC7E_SET_SURFACE_ADDRESS_HI_ISO_0, (edge >> 32) as u32), NVCC7E_SET_SURFACE_ADDRESS_LO_ISO_0, lo_iso_word(edge, SURFACE_TARGET_PHYSICAL_NVM, false)), "a surface that ends past VRAM");
        dev.scanout_push_raw(&good).unwrap();
        rig.vblank();
        assert_eq!((rig.stats().win_exceptions, rig.stats().flips_submitted, rig.stats().flips_latched), (exceptions, 1, 1), "the whole state is taken");
        assert_eq!(rig.scanout(), rig.read_surface(&dev, &a));
        rig.finish(dev);
    }

    #[test]
    fn mock_latches_once_per_vblank() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let (a, b) = (rig.surface(&mut dev), rig.surface(&mut dev));
        // No vblank, no latch; one flip, one latch, however many vblanks follow.
        let first = state_words(&rig, &dev, &a, 1);
        dev.scanout_push_raw(&first).unwrap();
        assert_eq!((rig.stats().flips_submitted, rig.stats().flips_latched), (1, 0));
        for _ in 0..3 {
            rig.vblank();
        }
        assert_eq!((rig.stats().flips_latched, rig.stats().vblanks, rig.stats().max_latches_per_vblank), (1, 3, 1));
        // Two updates before a vblank: the second holds the channel until the first latched.
        let (image_a, image_b) = (image_of(&rig, &dev, &a), image_of(&rig, &dev, &b));
        let two: Vec<u32> = [flip_words(2, &image_b), flip_words(3, &image_a)].concat();
        dev.scanout_push_raw(&two).unwrap();
        let (put, get) = rig.display(|d| d.window_put_get().unwrap());
        assert_eq!((rig.stats().flips_submitted, put - get), (2, 2), "the second update is not taken yet");
        rig.vblank();
        assert_eq!((rig.stats().flips_latched, rig.scanout()), (2, rig.read_surface(&dev, &b)));
        let (put, get) = rig.display(|d| d.window_put_get().unwrap());
        assert_eq!((rig.stats().flips_submitted, put, rig.stats().flips_latched), (3, get, 2), "taken at the vblank, shown at the next");
        rig.vblank();
        assert_eq!((rig.stats().flips_latched, rig.scanout()), (3, rig.read_surface(&dev, &a)));
        assert_eq!(rig.stats().max_latches_per_vblank, 1);
        assert!(rig.stats().flips_latched <= rig.stats().vblanks);
        // The count is of what happened, not of what should: a channel that asks for
        // immediate flips gets two between vblanks, and the display says so.
        let now: Vec<u32> = [with(&state_words(&rig, &dev, &b, 4), NVCC7E_SET_PRESENT_CONTROL, 0x10), flip_words(5, &image_a).to_vec()].concat();
        dev.scanout_push_raw(&now).unwrap();
        assert_eq!((rig.stats().flips_latched, rig.scanout()), (5, rig.read_surface(&dev, &a)), "no vblank was needed");
        rig.vblank();
        assert_eq!((rig.stats().max_latches_per_vblank, rig.stats().win_exceptions), (2, 0));
        rig.finish(dev);
    }

    #[test]
    fn mock_unknown_method_stops_only_window_channel() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let (a, b) = (rig.surface(&mut dev), rig.surface(&mut dev));
        dev.try_flip(&a).unwrap();
        rig.vblank();
        let before = rig.tx.with_hw(|hw, _| (hw.stats.mmu_faults, hw.rm_object_count(), hw.channel_count()));
        // A method the window class does not have.
        dev.scanout_push_raw(&[disp_header(1, 0x0F00), 0x1234]).unwrap();
        assert_eq!(rig.stats().win_exceptions, 1);
        assert!(rig.display(|d| d.last_error.clone()).unwrap().contains("no method at 0xf00"));
        // The window channel takes nothing more: a flip behind it never latches.
        assert_eq!(dev.try_flip(&b).unwrap(), Some(2));
        for _ in 0..4 {
            rig.vblank();
        }
        let (put, get) = rig.display(|d| d.window_put_get().unwrap());
        assert!(put > get, "GET stays where the channel stopped");
        assert_eq!((rig.stats().flips_submitted, rig.stats().flips_latched, dev.flip_completed()), (1, 1, 1));
        assert_eq!(rig.scanout(), rig.read_surface(&dev, &a), "the screen keeps the last latched image");
        // Everything else runs: the GPFIFO channel copies, RM answers, nothing faulted.
        let text = *b"the engines run on";
        let scratch = dev.alloc_vram(4096, 4096).unwrap();
        dev.dma_h2d(scratch, &text).unwrap();
        let mut back = [0u8; 18];
        dev.dma_d2h(&mut back, scratch).unwrap();
        assert_eq!(back, text);
        dev.poll_events().unwrap();
        assert_eq!(dev.fault_va(), None);
        assert_eq!(rig.tx.with_hw(|hw, _| (hw.stats.mmu_faults, hw.rm_object_count(), hw.channel_count())), before);
        assert_eq!(rig.tx.with_hw(|hw, _| hw.last_error.clone()), None, "the device itself refused nothing");
        // A new window channel is a new start: the stop went with the old one.
        rig.tx.delay_us(3 * rig::PERIOD_US + 1);
        assert_eq!(dev.scanout_state(), ScanoutState::Degraded);
        rig.finish(dev);
    }

    /// I1 with the display as the reader (D3): over frames and vblanks in every order, the
    /// buffer the chain hands the renderer is never the one on the screen, nor the one a
    /// pending flip puts there at the next vblank.
    #[test]
    fn swap_chain_with_display_reader_never_draws_scanned_buffer() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let bufs = [rig.surface(&mut dev), rig.surface(&mut dev)];
        let mut chain = SwapChain::new(bufs[0], bufs[1]).unwrap();
        let (mut render_fence, mut drawn, mut flipped, mut busy, mut held) = (0u64, 0u32, 0u32, 0u32, 0u32);
        // The newest front a flip was sent for.
        let mut shown = 0u64;
        let mut rng = 0x2545_F491u32;
        for step in 0..400 {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            // The renderer: a frame into the back buffer when the chain gives it out.
            match chain.acquire_back(dev.flip_completed()).copied() {
                Some(back) => {
                    let at = (true, rig.vram_offset(&dev, &back));
                    let (armed, pending) = rig.display(|d| d.armed_and_pending());
                    assert_ne!(armed, at, "step {step}: the renderer got the buffer on the screen");
                    assert_ne!(pending, Some(at), "step {step}: the renderer got the buffer the next vblank shows");
                    rig.fill(&dev, &back);
                    render_fence += 1;
                    chain.commit(render_fence).unwrap();
                    drawn += 1;
                }
                None => held += 1,
            }
            // The frame completes now or a step later.
            let render_done = if rng & 1 == 0 { render_fence } else { render_fence.saturating_sub(1) };
            chain.poll(render_done);
            // The presenter: one flip a new front, never waiting.
            if chain.flips() > shown {
                let front = *chain.front().unwrap();
                match dev.try_flip(&front).unwrap() {
                    Some(n) => {
                        chain.mark_read(n + 1);
                        shown = chain.flips();
                        flipped += 1;
                        if flipped == 1 {
                            let before = (dev.fence_waits(), rig.window_put(), rig.tx.monotonic_ns());
                            assert_eq!(dev.try_flip(&front), Ok(None), "a second present before vblank is busy");
                            assert_eq!((dev.fence_waits(), rig.window_put(), rig.tx.monotonic_ns()), before);
                            busy += 1;
                        }
                    }
                    None => busy += 1,
                }
            }
            // Vblanks come when they come: none, one or two a step.
            for _ in 0..[0, 0, 1, 1, 1, 2, 0, 1][(rng >> 8 & 7) as usize] {
                rig.vblank();
                // What the head scans is a whole frame: the buffer is not the back buffer.
                if let Some(back) = chain.acquire_back(dev.flip_completed()).copied() {
                    assert_ne!(rig.display(|d| d.armed_and_pending().0), (true, rig.vram_offset(&dev, &back)), "step {step}");
                }
            }
        }
        assert_eq!(rig.tx.with_hw(|hw, _| hw.stats.dropped_msgs), 0, "a semaphore-only presenter leaves the GSP queue available");
        assert!(!rig.display_classes().contains(&NV01_EVENT), "polling the semaphore needs no wake event");
        assert!(drawn > 100 && flipped > 100, "the chain keeps moving: {drawn} frames, {flipped} flips");
        assert!(busy > 0 && held > 0, "and both sides were held back at times: {busy} busy flips, {held} frames held");
        assert_eq!(rig.stats().flips_latched + u64::from(rig.display(|d| d.armed_and_pending().1.is_some())), u64::from(flipped));
        assert_eq!((rig.stats().max_latches_per_vblank, rig.stats().win_exceptions, dev.scanout_state()), (1, 0, ScanoutState::Live));
        rig.finish(dev);
    }
}
