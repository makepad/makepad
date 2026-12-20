//! Direct scanout (Slice 6D): the screen reads a finished frame straight from VRAM at a vblank,
//! with no copy.
//!
//! The driver takes over one thing only, the image of the window the firmware already shows
//! on a head. It allocates the display root and that window's channel and never a core
//! channel, so the timing generator, the output and the link the firmware trained are not
//! touched (D1). A flip is ten words in the window channel's pushbuffer and one write of its
//! `PUT`; the display latches it at the next vblank and writes the flip's 64-bit sequence
//! number into a pinned semaphore page, which `flip_completed` reads. That page is the fence
//! of the display as a reader of a `SwapChain`: `mark_read(n + 1)` after flip `n`,
//! `acquire_back(flip_completed())`.
//!
//! At most one flip is ever unlatched, and `try_flip` never waits: while one is pending it
//! answers `None` (D2). What the driver cannot know it says (`ScanoutState`):
//! - `Unknown`: the first flip did not latch within three refresh periods. The screen may
//!   show the firmware's surface or the flipped one, so the caller writes both.
//! - `Degraded`: a later flip failed to release for three periods. Either its previous
//!   surface or the delayed flip can be on screen. Both remain display readers.
//!
//! Method offsets, fields and formats are the window channel class headers' (`C97E` to `CC7E`
//! have them at the same places). What those headers do not hold is this driver's working
//! layout, agreed with the display mock through `GspAbiProfile` and marked below: the
//! control that reports the firmware's scanout, the window channel's allocation parameters,
//! where its user area is, the unit of `PUT` (words) and of the pitch (64 bytes), the
//! semaphore's place in its page (offset 0), the composition values and the wake event. Layer
//! B locks each one on silicon.

use crate::disp_multi::{disp_event_handle, disp_window_handle};
use crate::gsp_rpc::{le32, le64, put32, put64, GspRpcChannel};
use crate::regs::*;
use crate::surface::{Surface3d, SurfaceFormat, SurfaceLayout};
use crate::transport::{DmaBuf, NvTransport};
use crate::{NvError, VramHeap, H_CLIENT, H_DEVICE};
use std::cell::Cell;
use std::sync::atomic::{fence, Ordering};

// --- The window channel: its user area and its methods ---

pub const NVCC7E_PUT: u32 = 0x0000;
pub const NVCC7E_GET: u32 = 0x0004;
pub const NVCC7E_UPDATE: u32 = 0x0200;
pub const NVCC7E_GET_LINE: u32 = 0x0208;
pub const NVCC7E_SET_SEMAPHORE_CONTROL: u32 = 0x020C;
pub const NVCC7E_SET_SEMAPHORE_RELEASE: u32 = 0x0214;
pub const NVCC7E_SET_SIZE: u32 = 0x0224;
pub const NVCC7E_SET_STORAGE: u32 = 0x0228;
pub const NVCC7E_SET_PARAMS: u32 = 0x022C;
pub const NVCC7E_SET_PLANAR_STORAGE_0: u32 = 0x0230;
pub const NVCC7E_SET_SEMAPHORE_RELEASE_HI: u32 = 0x023C;
pub const NVCC7E_SET_POINT_IN_0: u32 = 0x0290;
pub const NVCC7E_SET_SIZE_IN: u32 = 0x0298;
pub const NVCC7E_SET_SIZE_OUT: u32 = 0x02A4;
pub const NVCC7E_SET_COMPOSITION_CONTROL: u32 = 0x02EC;
pub const NVCC7E_SET_COMPOSITION_CONSTANT_ALPHA: u32 = 0x02F0;
pub const NVCC7E_SET_COMPOSITION_FACTOR_SELECT: u32 = 0x02F4;
pub const NVCC7E_SET_PRESENT_CONTROL: u32 = 0x0308;
pub const NVCC7E_SET_INTERLOCK_FLAGS: u32 = 0x0370;
pub const NVCC7E_SET_WINDOW_INTERLOCK_FLAGS: u32 = 0x0374;
pub const NVCC7E_SET_SURFACE_ADDRESS_HI_SEMAPHORE: u32 = 0x0640;
pub const NVCC7E_SET_SURFACE_ADDRESS_LO_SEMAPHORE: u32 = 0x0644;
pub const NVCC7E_SET_SURFACE_ADDRESS_HI_ISO_0: u32 = 0x0658;
pub const NVCC7E_SET_SURFACE_ADDRESS_LO_ISO_0: u32 = 0x0670;

/// The image state of a window: every method a flip of a fresh channel sends before its
/// `UPDATE`. (`UPDATE` is the trigger and `GET_LINE` holds no state.)
pub const WINDOW_STATE_METHODS: [u32; 20] = [
    NVCC7E_SET_SEMAPHORE_CONTROL,
    NVCC7E_SET_SURFACE_ADDRESS_HI_SEMAPHORE,
    NVCC7E_SET_SURFACE_ADDRESS_LO_SEMAPHORE,
    NVCC7E_SET_SIZE,
    NVCC7E_SET_STORAGE,
    NVCC7E_SET_PARAMS,
    NVCC7E_SET_PLANAR_STORAGE_0,
    NVCC7E_SET_POINT_IN_0,
    NVCC7E_SET_SIZE_IN,
    NVCC7E_SET_SIZE_OUT,
    NVCC7E_SET_COMPOSITION_CONTROL,
    NVCC7E_SET_COMPOSITION_CONSTANT_ALPHA,
    NVCC7E_SET_COMPOSITION_FACTOR_SELECT,
    NVCC7E_SET_PRESENT_CONTROL,
    NVCC7E_SET_INTERLOCK_FLAGS,
    NVCC7E_SET_WINDOW_INTERLOCK_FLAGS,
    NVCC7E_SET_SEMAPHORE_RELEASE_HI,
    NVCC7E_SET_SEMAPHORE_RELEASE,
    NVCC7E_SET_SURFACE_ADDRESS_HI_ISO_0,
    NVCC7E_SET_SURFACE_ADDRESS_LO_ISO_0,
];

/// `SET_SEMAPHORE_CONTROL`: no acquire before the flip, a 64-bit release, and with
/// `REL_MODE_WRITE_AWAKEN` an event beside the write.
pub const SEMAPHORE_CONTROL_SKIP_ACQ: u32 = 1 << 11;
pub const SEMAPHORE_CONTROL_REL_MODE_WRITE_AWAKEN: u32 = 1 << 14;
pub const SEMAPHORE_CONTROL_PAYLOAD_64BIT: u32 = 1 << 15;
/// `SET_SURFACE_ADDRESS_LO_*`: ADDRESS 31:4, TARGET 3:2, KIND 1 (the image only), ENABLE 0.
pub const SURFACE_TARGET_IOVA: u32 = 0;
pub const SURFACE_TARGET_PHYSICAL_NVM: u32 = 1;
pub const SURFACE_TARGET_PHYSICAL_PCI: u32 = 2;
pub const SURFACE_TARGET_PHYSICAL_PCI_COHERENT: u32 = 3;
pub const SURFACE_KIND_BLOCKLINEAR: u32 = 1 << 1;
pub const SURFACE_ENABLE: u32 = 1 << 0;
/// `SET_PARAMS.FORMAT`, the packed four-byte RGB formats. The class names components from the
/// word's top byte down.
pub const WINDOW_FORMAT_A8R8G8B8: u32 = 0xCF;
pub const WINDOW_FORMAT_X8R8G8B8: u32 = 0xE6;
pub const WINDOW_FORMAT_A8B8G8R8: u32 = 0xD5;
pub const WINDOW_FORMAT_X8B8G8R8: u32 = 0xF9;
/// Largest pitch field value.
pub const WINDOW_PITCH_MAX: u32 = 0x1FFF;
/// `SET_PRESENT_CONTROL`: one flip a vblank at most, latched at the vblank (`NON_TEARING`).
pub const PRESENT_CONTROL_VSYNC: u32 = 1;

/// The window channel's pushbuffer: one page, 1024 words, which every class's `PUT` reaches.
pub const WINDOW_PUSHBUF_BYTES: usize = 4096;
/// A flip that has not latched this many refresh periods after it was sent is late.
pub const LATCH_BOUND_PERIODS: u64 = 3;

/// The RM handles of the display objects (head 0's window and event; `disp_multi` has the
/// other heads').
pub const H_DISP_COMMON: u32 = 0xC1D0_0020;
pub const H_DISP: u32 = 0xC1D0_000C;
pub const H_DISP_WINDOW: u32 = 0xC1D0_000D;
pub const H_DISP_EVENT: u32 = 0xC1D0_000E;

/// A display pushbuffer method header: opcode 31:29 (0 a method), count 27:18, offset 15:2.
pub const fn disp_header(count: u32, offset: u32) -> u32 {
    (count & 0x3FF) << 18 | (offset & 0xFFFC)
}

/// `(opcode, count, byte offset)` of a display pushbuffer header.
pub const fn decode_disp_header(w: u32) -> (u32, u32, u32) {
    (w >> 29, (w >> 18) & 0x3FF, w & 0xFFFC)
}

pub const DISP_OPCODE_METHOD: u32 = 0;
pub const DISP_OPCODE_JUMP: u32 = 1;

/// The header that sends the display back to word `to_word` of its pushbuffer.
pub const fn disp_jump(to_word: u32) -> u32 {
    DISP_OPCODE_JUMP << 29 | (to_word << 2) & 0xFFFC
}

/// `SET_SURFACE_ADDRESS_LO_ISO`'s word for an image at `address`.
pub const fn lo_iso_word(address: u64, target: u32, blocklinear: bool) -> u32 {
    (address as u32 & !0xF) | (target & 3) << 2 | if blocklinear { SURFACE_KIND_BLOCKLINEAR } else { 0 } | SURFACE_ENABLE
}

/// `SET_PARAMS.FORMAT` for a screen surface (its alpha byte is not shown); None for a format
/// no window scans as packed four-byte RGB.
pub const fn window_format(format: SurfaceFormat) -> Option<u32> {
    match format {
        SurfaceFormat::Bgra8 => Some(WINDOW_FORMAT_X8R8G8B8),
        SurfaceFormat::Rgba8 => Some(WINDOW_FORMAT_X8B8G8R8),
        _ => None,
    }
}

/// The hash the display mock's display keeps of a picture it scanned (FNV-1a over its
/// texels as little-endian words): `picture` is the raster's rows without padding, four bytes
/// a texel as blue, green, red and 0xFF. A gate hashes its reference frames the same way.
pub fn picture_hash(picture: &[u8]) -> u64 {
    picture.chunks_exact(4).fold(0xCBF2_9CE4_8422_2325, |h, t| (h ^ u64::from(u32::from_le_bytes([t[0], t[1], t[2], t[3]]))).wrapping_mul(0x0000_0100_0000_01B3))
}

/// `format` is one of the packed four-byte RGB codes.
pub const fn is_packed_rgb32(format: u32) -> bool {
    matches!(format, WINDOW_FORMAT_A8R8G8B8 | WINDOW_FORMAT_X8R8G8B8 | WINDOW_FORMAT_A8B8G8R8 | WINDOW_FORMAT_X8B8G8R8)
}

/// The head ignores the high byte for both X and A variants.
pub fn same_rgb_order(a: u32, b: u32) -> bool {
    is_packed_rgb32(a) && is_packed_rgb32(b)
        && matches!(a, WINDOW_FORMAT_X8R8G8B8 | WINDOW_FORMAT_A8R8G8B8) == matches!(b, WINDOW_FORMAT_X8R8G8B8 | WINDOW_FORMAT_A8R8G8B8)
}

// --- Classes ---

/// One generation of the display classes. `put_ptr_bits` is the width of the window channel's
/// `PUT` pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispClassSet {
    pub root: u32,
    pub caps: u32,
    pub core: u32,
    pub window: u32,
    pub put_ptr_bits: u8,
}

/// The sets whose window binds its surface by address, newest first.
pub const DISP_CLASS_SETS: [DispClassSet; 4] = [
    DispClassSet { root: NVCC70_DISPLAY, caps: NVCC73_DISP_CAPABILITIES, core: NVCC7D_CORE_CHANNEL_DMA, window: NVCC7E_WINDOW_CHANNEL_DMA, put_ptr_bits: 14 },
    DispClassSet { root: NVCB70_DISPLAY, caps: NVCB73_DISP_CAPABILITIES, core: NVCB7D_CORE_CHANNEL_DMA, window: NVCB7E_WINDOW_CHANNEL_DMA, put_ptr_bits: 14 },
    DispClassSet { root: NVCA70_DISPLAY, caps: NVCA73_DISP_CAPABILITIES, core: NVCA7D_CORE_CHANNEL_DMA, window: NVCA7E_WINDOW_CHANNEL_DMA, put_ptr_bits: 14 },
    DispClassSet { root: NVC970_DISPLAY, caps: NVC973_DISP_CAPABILITIES, core: NVC97D_CORE_CHANNEL_DMA, window: NVC97E_WINDOW_CHANNEL_DMA, put_ptr_bits: 10 },
];

/// The newest set whose root and window channel the GPU both lists. A GPU with only a
/// context-DMA display, or with none, says so: the caller keeps copying to the screen.
pub fn pick_disp_class_set(listed: &[u32]) -> Result<DispClassSet, ScanoutRefusal> {
    if let Some(set) = DISP_CLASS_SETS.iter().find(|s| listed.contains(&s.root) && listed.contains(&s.window)) {
        return Ok(*set);
    }
    if listed.contains(&NVC770_DISPLAY) {
        return Err(ScanoutRefusal::ContextDmaClass(NVC770_DISPLAY));
    }
    Err(ScanoutRefusal::NoDisplayClass)
}

/// The mode the firmware left on the screen, as the boot framebuffer describes it. It
/// reports its size and format. The active head and window come from the firmware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareMode {
    pub w: u32,
    pub h: u32,
    pub format: SurfaceFormat,
}

impl FirmwareMode {
    /// A native block-linear front or the pitch front used during firmware handover.
    pub fn matches_surface(self, surface: &Surface3d) -> bool {
        let expected = match surface.layout {
            SurfaceLayout::Pitch => Surface3d::color(surface.ptr, self.w, self.h, self.format),
            SurfaceLayout::BlockLinear { .. } => Surface3d::color_blocklinear(surface.ptr, self.w, self.h, self.format),
        };
        window_format(self.format).is_some() && expected.as_ref() == Ok(surface)
    }
}

/// Why the screen cannot be flipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanoutRefusal {
    /// This silicon profile has no verified display layout.
    Unconfirmed,
    /// The GPU lists no display class set this driver knows.
    NoDisplayClass,
    /// Its newest display root binds surfaces through a context DMA object.
    ContextDmaClass(u32),
    /// GSP-RM refused an object or the control, with this status.
    RmRefused(u32),
    /// The firmware scans another size, a format no packed RGB surface replaces, or no raster.
    ModeMismatch,
    /// The mode is not one a pitch-layout RGBA8 or BGRA8 surface can show.
    NotPitchLayout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanoutState {
    /// No flip is possible; frames go to the firmware's framebuffer.
    Unavailable(ScanoutRefusal),
    /// The firmware's surface is on the screen (also while the first flip is on its way).
    Firmware,
    /// The screen shows the surfaces `try_flip` is given.
    Live,
    /// The first flip did not latch in time: the firmware's surface or the flipped one.
    Unknown,
    /// A live flip missed its latch deadline. Its source may still latch later.
    Degraded,
}

/// What the firmware scans out on a head (the reply of `GspAbiProfile::disp_ctrl_fw_scanout`;
/// working layout): its raster, and the surface armed on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FwScanout {
    pub head: u32,
    pub window: u32,
    pub w: u32,
    pub h: u32,
    /// `SET_PARAMS.FORMAT`.
    pub format: u32,
    /// Bytes from row to row.
    pub pitch: u32,
    /// `SET_SURFACE_ADDRESS_LO_ISO.TARGET` and the address in it.
    pub target: u32,
    pub address: u64,
    pub refresh_hz: u32,
}

impl FwScanout {
    pub const LEN: usize = 40;
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        for w in [self.head, self.w, self.h, self.format, self.pitch, self.target] {
            put32(&mut v, w);
        }
        put64(&mut v, self.address);
        put32(&mut v, self.refresh_hz);
        put32(&mut v, self.window);
        v
    }
    pub fn from_bytes(b: &[u8]) -> Result<Self, NvError> {
        if b.len() < Self::LEN {
            return Err(NvError::FirmwareBad("a short firmware scanout reply"));
        }
        Ok(FwScanout { head: le32(b, 0), window: le32(b, 36), w: le32(b, 4), h: le32(b, 8), format: le32(b, 12), pitch: le32(b, 16), target: le32(b, 20), address: le64(b, 24), refresh_hz: le32(b, 32) })
    }
}

/// The firmware's active boot window on `head` (the request's first word). The caller owns
/// H_DISP_COMMON and has already checked this firmware profile's display layout.
pub(crate) fn firmware_scanout_head<T: NvTransport>(rpc: &mut GspRpcChannel<'_, T>, head: u32) -> Result<FwScanout, NvError> {
    let mut params = [0; FwScanout::LEN];
    params[..4].copy_from_slice(&head.to_le_bytes());
    let ctrl = rpc.abi().disp_ctrl_fw_scanout;
    FwScanout::from_bytes(&rpc.rm_control(H_CLIENT, H_DISP_COMMON, ctrl, &params)?)
}

/// The window channel's allocation parameters (working layout, revision
/// `MOCK_DISP_WINDOW_ALLOC_REV`): the window, the revision, and the pushbuffer's bus address
/// and size.
fn window_alloc_params(window: u8, abi: &GspAbiProfile, pushbuf_dma: u64, pushbuf_bytes: u32) -> Vec<u8> {
    let l = abi.disp_window_layout;
    let mut p = vec![0; l.bytes];
    p[l.window..l.window + 4].copy_from_slice(&u32::from(window).to_le_bytes());
    p[l.version..l.version + 4].copy_from_slice(&abi.disp_window_alloc_rev.to_le_bytes());
    p[l.push_address..l.push_address + 8].copy_from_slice(&pushbuf_dma.to_le_bytes());
    p[l.push_bytes..l.push_bytes + 4].copy_from_slice(&pushbuf_bytes.to_le_bytes());
    p
}

/// `NV0005_ALLOC_PARAMETERS`: the client, the object that raises the event, the event's class,
/// the notifier index and no data.
pub fn event_alloc_params(h_client: u32, h_src: u32, notify_index: u32) -> Vec<u8> {
    let mut p = Vec::new();
    for w in [h_client, h_src, NV01_EVENT, notify_index] {
        put32(&mut p, w);
    }
    put64(&mut p, 0);
    p
}
pub const EVENT_ALLOC_LEN: usize = 24;

/// An image a window shows: where it is and how its rows lie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowImage {
    pub w: u32,
    pub h: u32,
    /// `SET_PARAMS.FORMAT`.
    pub format: u32,
    /// Row stride in whole pitch units of the firmware profile.
    pub pitch: u32,
    pub layout: SurfaceLayout,
    pub target: u32,
    pub address: u64,
}

fn method(words: &mut Vec<u32>, offset: u32, value: u32) {
    words.push(disp_header(1, offset));
    words.push(value);
}

/// The ten words of a flip: the 64-bit sequence number the display releases when it latches,
/// the image's address, and the update. No interlock: the window flips alone.
pub fn flip_words(seq: u64, image: &WindowImage) -> [u32; 10] {
    [
        disp_header(1, NVCC7E_SET_SEMAPHORE_RELEASE_HI), (seq >> 32) as u32,
        disp_header(1, NVCC7E_SET_SEMAPHORE_RELEASE), seq as u32,
        disp_header(1, NVCC7E_SET_SURFACE_ADDRESS_HI_ISO_0), (image.address >> 32) as u32,
        disp_header(1, NVCC7E_SET_SURFACE_ADDRESS_LO_ISO_0), lo_iso_word(image.address, image.target, image.layout != SurfaceLayout::Pitch),
        disp_header(1, NVCC7E_UPDATE), 0,
    ]
}

/// A flip with the whole image state before it, as a channel's first flip sends it (a fresh
/// channel inherits nothing): the semaphore at `sem_dma`, then size, format, pitch, viewport,
/// composition, present control and no interlocks.
pub fn full_state_words(abi: &GspAbiProfile, seq: u64, image: &WindowImage, sem_dma: u64, awaken: bool) -> Vec<u32> {
    let size = image.h << 16 | image.w;
    let control = SEMAPHORE_CONTROL_SKIP_ACQ | SEMAPHORE_CONTROL_PAYLOAD_64BIT | if awaken { SEMAPHORE_CONTROL_REL_MODE_WRITE_AWAKEN } else { 0 };
    let mut w = Vec::with_capacity(2 * WINDOW_STATE_METHODS.len() + 2);
    method(&mut w, NVCC7E_SET_SEMAPHORE_CONTROL, control);
    method(&mut w, NVCC7E_SET_SURFACE_ADDRESS_HI_SEMAPHORE, (sem_dma >> 32) as u32);
    method(&mut w, NVCC7E_SET_SURFACE_ADDRESS_LO_SEMAPHORE, (sem_dma as u32 & !0xF) | SURFACE_TARGET_PHYSICAL_PCI_COHERENT << 2 | SURFACE_ENABLE);
    method(&mut w, NVCC7E_SET_SIZE, size);
    method(&mut w, NVCC7E_SET_STORAGE, match image.layout {
        SurfaceLayout::Pitch => 0,
        SurfaceLayout::BlockLinear { gob_height_log2 } => u32::from(gob_height_log2),
    });
    method(&mut w, NVCC7E_SET_PARAMS, image.format);
    method(&mut w, NVCC7E_SET_PLANAR_STORAGE_0, image.pitch / abi.disp_pitch_unit);
    method(&mut w, NVCC7E_SET_POINT_IN_0, 0);
    method(&mut w, NVCC7E_SET_SIZE_IN, size);
    method(&mut w, NVCC7E_SET_SIZE_OUT, size);
    method(&mut w, NVCC7E_SET_COMPOSITION_CONTROL, abi.disp_opaque_composition[0]);
    method(&mut w, NVCC7E_SET_COMPOSITION_CONSTANT_ALPHA, abi.disp_opaque_composition[1]);
    method(&mut w, NVCC7E_SET_COMPOSITION_FACTOR_SELECT, abi.disp_opaque_composition[2]);
    method(&mut w, NVCC7E_SET_PRESENT_CONTROL, PRESENT_CONTROL_VSYNC);
    method(&mut w, NVCC7E_SET_INTERLOCK_FLAGS, 0);
    method(&mut w, NVCC7E_SET_WINDOW_INTERLOCK_FLAGS, 0);
    w.extend(flip_words(seq, image));
    w
}

/// Where the display is, as far as the driver can know (`ScanoutState` without the refusal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Firmware,
    Live,
    Unknown,
    Degraded,
}

/// The window channel and what it needs: the display objects under RM, its pushbuffer and
/// the semaphore page, both pinned system memory the display reaches by bus address.
struct WinChannel<'a, T: NvTransport> {
    abi: &'static GspAbiProfile,
    mode: FirmwareMode,
    fw: FwScanout,
    /// The wake event's object (0: none was made).
    h_event: u32,
    pb: DmaBuf<'a, T>,
    sem: DmaBuf<'a, T>,
    /// BAR0 offset of the channel's user area.
    user: u32,
    /// The next free word of the pushbuffer, converted to PUT units at submission.
    put: u32,

    /// Permanent jump after the last complete ten-word flip slot. It lands just beyond
    /// the first flip's full state, so even a wrapping live flip only writes ten words.
    flip_wrap: u32,
    /// Layout of the last full state sent to the window.
    layout: Option<SurfaceLayout>,
    /// The sequence number of this channel's first flip (0: none yet).
    first: u64,
    /// When the newest flip was sent.
    flip_ns: u64,
    period_ns: u64,
    /// The newest flip went back to the firmware's surface.
    restoring: bool,
}

impl<T: NvTransport> WinChannel<'_, T> {
    fn done(&self) -> u64 {
        self.sem.read_u64(0).unwrap_or(0)
    }

    /// Words behind one `PUT` write. The caller knows the display has taken everything before
    /// (its last flip latched), so the ring may be reused from its start.
    fn push(&mut self, tx: &T, words: &[u32]) -> Result<(), NvError> {
        let first_words = 2 * (WINDOW_STATE_METHODS.len() as u32 + 1);
        if words.len() > (self.flip_wrap - first_words) as usize {
            return Err(NvError::InvalidArg("more words than the window channel's pushbuffer holds"));
        }
        if self.put + words.len() as u32 > self.flip_wrap {
            if self.put < self.flip_wrap {
                self.pb.write_u32(4 * self.put as usize, disp_jump(first_words))?;
            }
            self.put = first_words;
        }
        for &word in words {
            self.pb.write_u32(4 * self.put as usize, word)?;
            self.put += 1;
        }
        // The words are in memory before the display is told how far to read.
        fence(Ordering::SeqCst);
        tx.bar0_write32(self.user + NVCC7E_PUT, self.put * 4 / self.abi.disp_put_unit);
        Ok(())
    }
}

/// The display roots (`H_DISP_COMMON`, `H_DISP`) and the head count `H_DISP` reported. `own`: made
/// and freed with this channel; else `MultiScanout` holds them for every head and query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DispRoots { pub(crate) num_heads: u32, pub(crate) own: bool }

/// One head's scanout: the refusal or the window channel, and the display's fence.
pub(crate) struct Scanout<'a, T: NvTransport> {
    pub(crate) head: u8,
    pub(crate) roots: Option<DispRoots>,
    refusal: Option<ScanoutRefusal>,
    chan: Option<WinChannel<'a, T>>,
    /// An unknown first flip stays unknown. A delayed live channel can recover.
    phase: Cell<Phase>,
    /// The sequence number of the newest flip over the device's life (0: none).
    pub(crate) submitted: u64,
    /// What `flip_completed` answers while there is no channel.
    completed: u64,
    /// Wake events the display raised (`GspAbiProfile::disp_ev_win_sem`).
    pub(crate) wake_hints: u64,
    /// The pushbuffer and semaphore page of a window channel RM did not free: the display may
    /// still read and write them, so they go back with the device, after the GSP halted.
    hung: Vec<DmaBuf<'a, T>>,
}

const NO_CHANNEL: NvError = NvError::InvalidArg("no window channel: ensure_scanout first");
const NO_FLIPS: NvError = NvError::InvalidArg("the display takes no more flips in this state");

impl<'a, T: NvTransport> Scanout<'a, T> {
    pub(crate) fn new() -> Self {
        Scanout { head: 0, roots: None, refusal: None, chan: None, phase: Cell::new(Phase::Firmware), submitted: 0, completed: 0, wake_hints: 0, hung: Vec::new() }
    }
    pub(crate) fn for_head(head: u8) -> Self { Scanout { head, ..Self::new() } }
    pub(crate) fn has_channel(&self) -> bool { self.chan.is_some() }
    pub(crate) fn wakes_on_latch(&self) -> bool { self.chan.as_ref().is_some_and(|c| c.h_event != 0) }

    /// An UPDATE may be consumed but never latch. Only its semaphore establishes completion.
    fn settle(&self, tx: &T) -> (Phase, u64) {
        let Some(c) = &self.chan else { return (self.phase.get(), self.completed) };
        let done = c.done();
        let late = self.submitted > done && tx.monotonic_ns().saturating_sub(c.flip_ns) > LATCH_BOUND_PERIODS * c.period_ns;
        let phase = match self.phase.get() {
            Phase::Firmware if c.first != 0 && done >= c.first => Phase::Live,
            Phase::Firmware if c.first != 0 && late => Phase::Unknown,
            Phase::Live if late => Phase::Degraded,
            Phase::Degraded if done >= self.submitted
                && c.abi.disp_window_stopped.is_some_and(|off| tx.bar0_read32(c.user + off) == 0)
                && tx.bar0_read32(c.user + NVCC7E_GET) == c.put * 4 / c.abi.disp_put_unit => Phase::Live,
            p => p,
        };
        self.phase.set(phase);
        (phase, done)
    }

    pub(crate) fn state(&self, tx: &T) -> ScanoutState {
        self.settle(tx);
        self.current_state()
    }

    fn current_state(&self) -> ScanoutState {
        match self.phase.get() {
            Phase::Unknown => ScanoutState::Unknown,
            Phase::Degraded => ScanoutState::Degraded,
            Phase::Live => ScanoutState::Live,
            Phase::Firmware => match (&self.chan, self.refusal) {
                (None, Some(r)) => ScanoutState::Unavailable(r),
                _ => ScanoutState::Firmware,
            },
        }
    }

    pub(crate) fn completed(&self) -> u64 {
        self.chan.as_ref().map_or(self.completed, |c| c.done())
    }

    fn refuse(&mut self, why: ScanoutRefusal, err: NvError) -> NvError {
        self.refusal = Some(why);
        err
    }

    /// The display objects and the window channel for `mode`: three RM allocations and one
    /// control (and the wake event's object where the firmware raises one), 8 KiB of DMA, no
    /// flip. Nothing is left of a refused attempt but the reason (`state`).
    pub(crate) fn ensure(&mut self, tx: &'a T, rpc: &mut GspRpcChannel<'a, T>, abi: &'static GspAbiProfile, set: Result<DispClassSet, ScanoutRefusal>, mode: FirmwareMode, wake_hint: bool, heap: &VramHeap) -> Result<(), NvError> {
        if let Some(c) = &self.chan {
            return if c.mode == mode { Ok(()) } else { Err(NvError::InvalidArg("the window channel is up for another mode")) };
        }
        if self.phase.get() != Phase::Firmware {
            return Err(NvError::InvalidArg("the display's source is not known to be the firmware's: no takeover"));
        }
        self.refusal = None;
        if !abi.display_confirmed() {
            return Err(self.refuse(ScanoutRefusal::Unconfirmed, NvError::InvalidArg("unconfirmed firmware display layout")));
        }
        let set = match set {
            Ok(set) => set,
            Err(why) => return Err(self.refuse(why, NvError::InvalidArg("the GPU lists no display class set that scans out by address"))),
        };
        let pitch = Surface3d::color_pitch(mode.w.min(0xFFFF), mode.format);
        if window_format(mode.format).is_none() || mode.w == 0 || mode.h == 0 || mode.w > 0xFFFF || mode.h > 0xFFFF || pitch / abi.disp_pitch_unit > WINDOW_PITCH_MAX {
            return Err(self.refuse(ScanoutRefusal::NotPitchLayout, NvError::InvalidArg("no pitch-layout RGBA8 or BGRA8 surface shows this mode")));
        }
        // The pinned memory first: nothing of RM's to undo if the machine has none.
        let pb = DmaBuf::new(tx, WINDOW_PUSHBUF_BYTES, 0)?;
        let sem = DmaBuf::new(tx, 4096, 0)?;
        pb.fill(0, pb.len(), 0)?;
        sem.fill(0, sem.len(), 0)?;
        // The fence goes on from where the last channel left it.
        sem.write_u64(0, self.submitted)?;
        let mut made: Vec<(u32, u32)> = Vec::new();
        let (roots, head, h_window) = (self.roots, self.head, disp_window_handle(self.head));
        let built = (|| -> Result<(FwScanout, u32, u32), (Option<ScanoutRefusal>, NvError)> {
            let rm = |e: NvError| match e {
                NvError::GspRpc { status, .. } => (Some(ScanoutRefusal::RmRefused(status)), e),
                e => (None, e),
            };
            let num_heads = if let Some(r) = roots { r.num_heads } else {
                rpc.rm_alloc(H_CLIENT, H_DEVICE, H_DISP_COMMON, NV04_DISPLAY_COMMON, &[]).map_err(rm)?;
                made.push((H_DEVICE, H_DISP_COMMON));
                let heads = rpc.rm_alloc(H_CLIENT, H_DEVICE, H_DISP, set.root, &[0u8; 12]).map_err(rm)?;
                made.push((H_DEVICE, H_DISP));
                if heads.len() >= 4 { le32(&heads, 0) } else { 0 }
            };
            let fw = firmware_scanout_head(rpc, u32::from(head)).map_err(rm)?;
            if fw.head >= num_heads || fw.window >= 32 || (fw.w, fw.h) != (mode.w, mode.h) || !same_rgb_order(fw.format, window_format(mode.format).unwrap_or(0)) ||
                fw.pitch < fw.w * 4 || fw.pitch % abi.disp_pitch_unit != 0 || fw.pitch / abi.disp_pitch_unit > WINDOW_PITCH_MAX ||
                fw.address & 15 != 0 || !matches!(fw.target, SURFACE_TARGET_PHYSICAL_PCI | SURFACE_TARGET_PHYSICAL_NVM) ||
                (fw.target == SURFACE_TARGET_PHYSICAL_NVM && !heap.firmware_reserved(fw)) || fw.refresh_hz == 0 {
                return Err((Some(ScanoutRefusal::ModeMismatch), NvError::InvalidArg("the firmware's scanout is not the mode asked for")));
            }
            let params = window_alloc_params(fw.window as u8, abi, pb.dma(), pb.len() as u32);
            rpc.rm_alloc(H_CLIENT, H_DISP, h_window, set.window, &params).map_err(rm)?;
            made.push((H_DISP, h_window));
            // The wake event is a hint: a firmware that refuses it still flips.
            let mut h_event = 0;
            if wake_hint && abi.disp_ev_win_sem != 0 && rpc.rm_alloc(H_CLIENT, H_DISP, disp_event_handle(head), NV01_EVENT, &event_alloc_params(H_CLIENT, h_window, NVC370_NOTIFIERS_WIN_SEM_NOTIFICATION)).is_ok() {
                h_event = disp_event_handle(head);
            }
            Ok((fw, h_event, num_heads))
        })();
        match built {
            Ok((fw, h_event, num_heads)) => {
                self.roots.get_or_insert(DispRoots { num_heads, own: true });
                let pb_words = ((pb.len() / 4) as u32).min(1 << set.put_ptr_bits);
                let first_words = 2 * (WINDOW_STATE_METHODS.len() as u32 + 1);
                let flip_wrap = first_words + (pb_words - first_words - 1) / 10 * 10;
                pb.write_u32(4 * flip_wrap as usize, disp_jump(first_words))?;
                let user = abi.disp_user_base + (1 + fw.window) * abi.disp_user_stride;
                let period_ns = 1_000_000_000 / u64::from(fw.refresh_hz);
                self.chan = Some(WinChannel { abi, mode, fw, h_event, pb, sem, user, put: 0, flip_wrap, layout: None, first: 0, flip_ns: 0, period_ns, restoring: false });
                Ok(())
            }
            Err((why, err)) => {
                for &(parent, h) in made.iter().rev() {
                    let _ = rpc.rm_free(H_CLIENT, parent, h);
                }
                if let Some(why) = why {
                    self.refusal = Some(why);
                }
                Err(err)
            }
        }
    }

    /// Sends a flip to `image` if the last one latched; its sequence number, or None while the
    /// last one is pending. One memory read, the words, one MMIO write.
    fn flip(&mut self, tx: &T, image: &WindowImage, restoring: bool, done: u64) -> Result<Option<u64>, NvError> {
        let c = self.chan.as_mut().ok_or(NO_CHANNEL)?;
        if done < self.submitted {
            return Ok(None);
        }
        let seq = self.submitted.checked_add(1).filter(|n| *n < u64::MAX).ok_or(NvError::InvalidArg("display fence exhausted"))?;
        if restoring || c.restoring || c.layout != Some(image.layout) {
            c.push(tx, &full_state_words(c.abi, seq, image, c.sem.dma(), c.h_event != 0))?;
        } else {
            c.push(tx, &flip_words(seq, image))?;
        }
        c.layout = Some(image.layout);
        c.restoring = restoring;
        c.flip_ns = tx.monotonic_ns();
        if c.first == 0 {
            c.first = seq;
        }
        self.submitted = seq;
        Ok(Some(seq))
    }

    /// Shows `s` (a colour target of the mode's size and format, in the VRAM
    /// heap) from the next vblank on. `Ok(None)`: the last flip has not latched, try again
    /// with the next frame. Never waits.
    pub(crate) fn poll_flip(&mut self, tx: &T, heap: &VramHeap, surface: Option<&Surface3d>) -> Result<(ScanoutState, u64, Option<u64>), NvError> {
        let (_, done) = self.settle(tx);
        let state = self.current_state();
        let Some(s) = surface.filter(|_| matches!(state, ScanoutState::Firmware | ScanoutState::Live)) else {
            return Ok((state, done, None));
        };
        let c = self.chan.as_ref().ok_or(NO_CHANNEL)?;
        let format = window_format(s.format);
        if !c.mode.matches_surface(s) || s.pitch % c.abi.disp_pitch_unit != 0 || s.pitch / c.abi.disp_pitch_unit > WINDOW_PITCH_MAX {
            return Err(NvError::InvalidArg("scanout surface does not match the screen mode"));
        }
        let off = s.ptr.0.checked_sub(heap.va).filter(|off| heap.contains(*off, s.byte_len())).ok_or(NvError::InvalidArg("a scanout surface outside the VRAM heap"))?;
        let address = heap.phys + off;
        if address % 16 != 0 {
            return Err(NvError::InvalidArg("a scanout surface not 16-byte aligned in VRAM"));
        }
        let image = WindowImage { w: s.w, h: s.h, format: format.ok_or(NO_FLIPS)?, pitch: s.pitch, layout: s.layout, target: SURFACE_TARGET_PHYSICAL_NVM, address };
        Ok((state, done, self.flip(tx, &image, false, done)?))
    }

    /// Words as they are down the window channel, behind whatever it was sent before: what a
    /// broken producer would do. The gates' control for a window channel exception.
    pub(crate) fn push_raw(&mut self, tx: &T, words: &[u32]) -> Result<(), NvError> {
        self.chan.as_mut().ok_or(NO_CHANNEL)?.push(tx, words)
    }

    /// Flips back to the surface the firmware had on the screen (its target, address and pitch
    /// from the control's reply), with the whole image state. `Ok(None)`: a flip is pending.
    /// Never waits.
    pub(crate) fn restore_flip(&mut self, tx: &T) -> Result<Option<u64>, NvError> {
        let c = self.chan.as_ref().ok_or(NO_CHANNEL)?;
        let fw = c.fw;
        if fw.pitch % c.abi.disp_pitch_unit != 0 || fw.pitch / c.abi.disp_pitch_unit > WINDOW_PITCH_MAX {
            return Err(NvError::InvalidArg("the firmware's surface has a pitch no window takes"));
        }
        let image = WindowImage { w: fw.w, h: fw.h, format: fw.format, pitch: fw.pitch, layout: SurfaceLayout::Pitch, target: fw.target, address: fw.address };
        self.flip(tx, &image, true, self.completed())
    }

    /// Gives the screen back: the firmware's own surface is flipped in again (when the display
    /// showed ours), then the window channel, the display objects and their DMA are freed.
    /// True: the firmware's surface is on the screen. False: the display may still read VRAM
    /// it was flipped to, which the caller keeps out of use; no takeover follows on this
    /// device. A teardown path: it waits for at most two latch bounds.
    pub(crate) fn release(&mut self, tx: &T, rpc: &mut GspRpcChannel<'a, T>) -> Result<bool, NvError> {
        loop {
            if let Some(restored) = self.poll_release(tx, rpc)? { return Ok(restored); }
            if let Some(c) = &self.chan { tx.delay_us((c.period_ns / 8000).max(1)); }
        }
    }

    /// One release step. None leaves the channel and all DMA owned until the pending flip
    /// (or the subsequent firmware restore) latches or misses its deadline.
    pub(crate) fn poll_release(&mut self, tx: &T, rpc: &mut GspRpcChannel<'a, T>) -> Result<Option<bool>, NvError> {
        let Some(c) = self.chan.as_ref() else { return Ok(Some(self.phase.get() == Phase::Firmware)) };
        let (phase, done) = self.settle(tx);
        let mut restore_error = None;
        let restored = match phase {
            Phase::Unknown | Phase::Degraded => false,
            _ if done < self.submitted => return Ok(None),
            Phase::Firmware => true,
            Phase::Live if c.restoring => true,
            Phase::Live => match self.restore_flip(tx) {
                Ok(_) => return Ok(None),
                Err(err) => { restore_error = Some(err); false }
            },
        };
        let c = self.chan.take().expect("display channel was present");
        self.completed = self.completed.max(c.done());
        let mut first = None;
        let own = self.roots.is_some_and(|r| r.own);
        if own { self.roots = None; }
        let handles = [(c.h_event != 0).then_some((H_DISP, c.h_event)), Some((H_DISP, disp_window_handle(self.head))), own.then_some((H_DEVICE, H_DISP)), own.then_some((H_DEVICE, H_DISP_COMMON))];
        for (parent, h) in handles.into_iter().flatten() {
            if let Err(e) = rpc.rm_free(H_CLIENT, parent, h) {
                first.get_or_insert(e);
            }
        }
        self.phase.set(match (restored, phase) {
            (true, _) => Phase::Firmware,
            (false, Phase::Degraded) => Phase::Degraded,
            (false, _) => Phase::Unknown,
        });
        match first {
            Some(e) => {
                let WinChannel { pb, sem, .. } = c;
                self.hung.extend([pb, sem]);
                Err(e)
            }
            None => restore_error.map_or(Ok(Some(restored)), Err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_disp::rig::{self, Rig};

    fn image() -> WindowImage {
        WindowImage { w: 640, h: 480, format: WINDOW_FORMAT_X8R8G8B8, pitch: 2560, layout: SurfaceLayout::Pitch, target: SURFACE_TARGET_PHYSICAL_NVM, address: 0x1_2345_6780 }
    }

    /// The words as `(offset, value)` writes; a header that is not a one-word method fails.
    fn methods(words: &[u32]) -> Vec<(u32, u32)> {
        words.chunks(2).map(|m| {
            assert_eq!(decode_disp_header(m[0]).0, DISP_OPCODE_METHOD);
            assert_eq!(decode_disp_header(m[0]).1, 1, "one data word a header");
            (decode_disp_header(m[0]).2, m[1])
        }).collect()
    }

    #[test]
    fn disp_push_header_words_match_header() {
        // METHOD_COUNT 27:18, METHOD_OFFSET 15:2, opcode 31:29 zero for a method.
        assert_eq!(disp_header(1, NVCC7E_UPDATE), 1 << 18 | 0x200);
        assert_eq!(disp_header(3, NVCC7E_SET_SURFACE_ADDRESS_LO_ISO_0), 3 << 18 | 0x670);
        assert_eq!(disp_header(0x3FF, 0xFFFC), 0x0FFC_FFFC, "a full count and offset leave the opcode and bits 17:16 clear");
        for (count, offset) in [(1, 0x200), (2, 0x224), (5, 0x658), (0x3FF, 0xFFFC)] {
            assert_eq!(decode_disp_header(disp_header(count, offset)), (DISP_OPCODE_METHOD, count, offset));
        }
        assert_eq!(disp_header(1, 0x203), disp_header(1, 0x200), "offsets are whole words");
        // The jump: opcode 1, JUMP_OFFSET 15:2.
        assert_eq!(disp_jump(0), 0x2000_0000);
        assert_eq!(decode_disp_header(disp_jump(5)), (DISP_OPCODE_JUMP, 0, 20));
        // The user area and the sets' pointer widths.
        assert_eq!((NVCC7E_PUT, NVCC7E_GET), (0, 4));
        assert_eq!(DISP_CLASS_SETS.map(|s| (s.window, s.put_ptr_bits)), [(0xCC7E, 14), (0xCB7E, 14), (0xCA7E, 14), (0xC97E, 10)]);
        assert!(DISP_CLASS_SETS.iter().all(|s| WINDOW_PUSHBUF_BYTES / 4 <= 1 << s.put_ptr_bits), "one page of pushbuffer fits every PUT");
    }

    #[test]
    fn flip_words_are_ten_and_match_offsets() {
        let w = flip_words(0x0000_0007_0000_0009, &image());
        assert_eq!(w.len(), 10);
        assert_eq!(
            methods(&w),
            vec![(0x23C, 7), (0x214, 9), (0x658, 1), (0x670, 0x2345_6785), (0x200, 0)],
            "release high and low, the image's address high and low, then the update with no interlock"
        );
    }

    #[test]
    fn lo_iso_word_packs_target_kind_enable() {
        assert_eq!(lo_iso_word(0x1_2345_6780, SURFACE_TARGET_PHYSICAL_NVM, false), 0x2345_6780 | 0x5, "VRAM, pitch, enabled");
        assert_eq!(lo_iso_word(0xE000_0000, SURFACE_TARGET_PHYSICAL_PCI, false), 0xE000_0000 | 0x9);
        assert_eq!(lo_iso_word(0x40, SURFACE_TARGET_PHYSICAL_PCI_COHERENT, true), 0x40 | 0xC | 0x2 | 0x1);
        assert_eq!(lo_iso_word(0xFFFF_FFFF, SURFACE_TARGET_IOVA, false), 0xFFFF_FFF1, "ADDRESS is bits 31:4");
        assert_eq!((window_format(SurfaceFormat::Bgra8), window_format(SurfaceFormat::Rgba8)), (Some(0xE6), Some(0xF9)));
        assert_eq!((window_format(SurfaceFormat::Rgba16F), window_format(SurfaceFormat::Depth32F)), (None, None));
    }

    #[test]
    fn first_flip_writes_full_image_state() {
        // The words: every state method once, each before the update, with the header's fields.
        let w = full_state_words(&ABI_PROFILE_MOCK, 1, &image(), 0x1_0000_3000, true);
        let m = methods(&w);
        for row in WINDOW_STATE_METHODS {
            assert_eq!(m.iter().filter(|(off, _)| *off == row).count(), 1, "method {row:#x} is sent once");
        }
        assert_eq!(m.len(), WINDOW_STATE_METHODS.len() + 1);
        assert_eq!(m.last(), Some(&(NVCC7E_UPDATE, 0)), "the update comes last");
        let value = |off: u32| m.iter().find(|(o, _)| *o == off).map(|(_, v)| *v).unwrap();
        assert_eq!(value(NVCC7E_SET_SEMAPHORE_CONTROL), 1 << 11 | 1 << 14 | 1 << 15, "no acquire, write and awaken, 64-bit");
        assert_eq!((value(NVCC7E_SET_SURFACE_ADDRESS_HI_SEMAPHORE), value(NVCC7E_SET_SURFACE_ADDRESS_LO_SEMAPHORE)), (1, 0x3000 | 0xD));
        assert_eq!([value(NVCC7E_SET_SIZE), value(NVCC7E_SET_SIZE_IN), value(NVCC7E_SET_SIZE_OUT)], [480 << 16 | 640; 3]);
        assert_eq!((value(NVCC7E_SET_PARAMS), value(NVCC7E_SET_PLANAR_STORAGE_0), value(NVCC7E_SET_POINT_IN_0)), (0xE6, 40, 0));
        assert_eq!((value(NVCC7E_SET_INTERLOCK_FLAGS), value(NVCC7E_SET_WINDOW_INTERLOCK_FLAGS), value(NVCC7E_SET_PRESENT_CONTROL)), (0, 0, 1));
        assert_eq!(full_state_words(&ABI_PROFILE_MOCK, 1, &image(), 0x1_0000_3000, false)[1], 1 << 11 | 1 << 15, "without an event the release only writes");

        // On the device: the first flip of a channel carries the state, the second ten words.
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        assert_eq!(dev.scanout_state(), ScanoutState::Firmware, "objects only: nothing is flipped yet");
        assert_eq!(rig.stats().flips_submitted, 0);
        let a = rig.surface(&mut dev);
        let b = rig.surface(&mut dev);
        assert_eq!(dev.try_flip(&a).unwrap(), Some(1));
        assert_eq!(rig.window_put(), (WINDOW_STATE_METHODS.len() as u32 + 1) * 2);
        assert_eq!(rig.stats().flips_submitted, 1, "the device took the first flip: every row was there");
        rig.vblank();
        assert_eq!(dev.try_flip(&b).unwrap(), Some(2));
        assert_eq!(rig.window_put(), (WINDOW_STATE_METHODS.len() as u32 + 1) * 2 + 10);
        rig.vblank();
        assert_eq!((dev.flip_completed(), rig.stats().flips_latched, dev.scanout_state()), (2, 2, ScanoutState::Live));
        rig.finish(dev);
    }

    #[test]
    fn try_flip_while_unlatched_is_busy_without_wait() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let (a, b) = (rig.surface(&mut dev), rig.surface(&mut dev));
        assert_eq!(dev.try_flip(&a).unwrap(), Some(1));
        let (waits, clock, rpcs, put) = (dev.fence_waits(), rig.tx.monotonic_ns(), rig.tx.with_hw(|hw, _| hw.stats.rpcs), rig.window_put());
        for _ in 0..5 {
            assert_eq!(dev.try_flip(&b).unwrap(), None, "D2: one unlatched flip at most");
        }
        assert_eq!((dev.fence_waits(), rig.tx.monotonic_ns(), rig.tx.with_hw(|hw, _| hw.stats.rpcs), rig.window_put()), (waits, clock, rpcs, put), "busy costs no wait, no time, no RPC and no word");
        assert_eq!((dev.flip_completed(), rig.stats().flips_submitted), (0, 1));
        rig.vblank();
        assert_eq!(dev.flip_completed(), 1);
        assert_eq!(dev.try_flip(&b).unwrap(), Some(2));
        assert_eq!(dev.try_flip(&a).unwrap(), None);
        rig.vblank();
        assert_eq!(rig.stats().max_latches_per_vblank, 1);
        // What is not the screen's surface is refused, and costs nothing.
        let small = Surface3d::color(a.ptr, rig::W / 2, rig::H, a.format).unwrap();
        let depth = Surface3d::depth(a.ptr, rig::W, rig::H, 0).unwrap();
        let outside = Surface3d::color(crate::GpuPtr(a.ptr.0 + (64 << 30)), rig::W, rig::H, a.format).unwrap();
        let different_pitch = Surface3d { pitch: a.pitch + 128, ..a };
        for s in [small, depth, outside, different_pitch] {
            assert!(matches!(dev.try_flip(&s), Err(NvError::InvalidArg(_))));
        }
        assert_eq!(rig.stats().flips_submitted, 2);
        rig.finish(dev);
    }

    #[test]
    fn flip_fence_is_64_bit_monotonic() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        // The fence starts just below the 32-bit edge, as after four billion frames.
        dev.mock_mut().unwrap().scanout.submitted = 0xFFFF_FFFE;
        dev.ensure_scanout_with_events(rig.mode(), true).unwrap();
        let irq = dev.fence_irq_handle().unwrap();
        assert!(dev.scanout_wakes_on_latch());
        assert_eq!(dev.flip_completed(), 0xFFFF_FFFE, "a fresh channel's page goes on from the last fence");
        let (a, b) = (rig.surface(&mut dev), rig.surface(&mut dev));
        let mut last = dev.flip_completed();
        for (n, want) in [0xFFFF_FFFFu64, 0x1_0000_0000, 0x1_0000_0001].into_iter().enumerate() {
            let s = if n % 2 == 0 { a } else { b };
            let before = rig.tx.irq_seq(irq).unwrap();
            assert_eq!(dev.try_flip(&s).unwrap(), Some(want));
            assert_eq!(rig.tx.irq_seq(irq).unwrap(), before);
            assert_eq!(dev.flip_completed(), last, "the fence moves at the latch, not at the flip");
            rig.vblank();
            assert_eq!(dev.flip_completed(), want, "the display released all 64 bits");
            assert_eq!(rig.tx.wait_irq(irq, before, 0), Ok(before.wrapping_add(1)));
            rig.vblank();
            assert_eq!(rig.tx.irq_seq(irq), Ok(before.wrapping_add(1)), "idle vblank wakes nobody");
            assert!(dev.flip_completed() > last);
            last = want;
        }
        // Across a release and a new takeover the fence only goes up.
        assert_eq!(rig.release(&mut dev), Ok(true));
        assert_eq!(dev.flip_completed(), 0x1_0000_0002, "the flip back to the firmware's surface is a flip like any other");
        assert_eq!(dev.scanout_state(), ScanoutState::Firmware);
        dev.ensure_scanout_with_events(rig.mode(), true).unwrap();
        assert_eq!(dev.flip_completed(), 0x1_0000_0002);
        assert_eq!(dev.try_flip(&a).unwrap(), Some(0x1_0000_0003));
        rig.vblank();
        assert_eq!(dev.flip_completed(), 0x1_0000_0003);
        // The wake event came with every latch and is only a hint.
        dev.poll_events().unwrap();
        assert_eq!(dev.mock().unwrap().scanout.wake_hints, 5, "one event a latch, from the display's notifier");
        rig.finish(dev);
    }

    /// D6 at the driver: every failed takeover leaves the reason and no object, and each late
    /// flip gets its verdict without a wait.
    #[test]
    fn scanout_refusals_and_late_flips_say_what_they_are() {
        // RM refuses a window: the objects go back.
        let rig = Rig::new(1);
        let mut dev = rig.boot();
        rig.display(|d| d.refuse_window = true);
        let before = (rig.tx.with_hw(|hw, _| hw.rm_object_count()), rig.tx.live_dma_allocs());
        assert!(matches!(dev.ensure_scanout(rig.mode()), Err(NvError::GspRpc { status: NV_ERR_INVALID_STATE, .. })));
        assert_eq!(dev.scanout_state(), ScanoutState::Unavailable(ScanoutRefusal::RmRefused(NV_ERR_INVALID_STATE)));
        assert_eq!((rig.tx.with_hw(|hw, _| hw.rm_object_count()), rig.tx.live_dma_allocs()), before, "a refused takeover leaves no object and no DMA");
        // Another size, and a format no window scans: refused before or after the control.
        let other = FirmwareMode { w: rig::W * 2, ..rig.mode() };
        assert!(dev.ensure_scanout(other).is_err());
        assert_eq!(dev.scanout_state(), ScanoutState::Unavailable(ScanoutRefusal::ModeMismatch));
        let float = FirmwareMode { format: SurfaceFormat::Rgba16F, ..rig.mode() };
        assert!(dev.ensure_scanout(float).is_err());
        assert_eq!(dev.scanout_state(), ScanoutState::Unavailable(ScanoutRefusal::NotPitchLayout));
        assert_eq!((rig.tx.with_hw(|hw, _| hw.rm_object_count()), rig.tx.live_dma_allocs()), before);
        let s = rig.surface(&mut dev);
        assert!(matches!(dev.try_flip(&s), Err(NvError::InvalidArg(_))), "no channel, no flip");
        assert_eq!(rig.release(&mut dev), Ok(true), "nothing was taken, nothing to give back");
        rig.finish(dev);

        // The first flip never latches (no vblank): Unknown after three periods, for good.
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let a = rig.surface(&mut dev);
        assert_eq!(dev.try_flip(&a).unwrap(), Some(1));
        rig.tx.delay_us(3 * rig::PERIOD_US);
        assert_eq!(dev.scanout_state(), ScanoutState::Firmware, "three periods are not over");
        rig.tx.delay_us(1);
        assert_eq!(dev.scanout_state(), ScanoutState::Unknown);
        rig.vblank();
        assert_eq!((dev.flip_completed(), dev.scanout_state()), (1, ScanoutState::Unknown), "a latch after the verdict does not undo it");
        assert!(matches!(dev.try_flip(&a), Err(NvError::InvalidArg(_))), "no more flips");
        assert_eq!(rig.release(&mut dev), Ok(false), "the display may read the flipped surface");
        assert!(dev.ensure_scanout(rig.mode()).is_err(), "and is not taken over again");
        assert_eq!(dev.scanout_state(), ScanoutState::Unknown);
        rig.finish(dev);

        // A consumed UPDATE without a release must also degrade. A healthy, drained channel resumes after its late release.
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let (a, b) = (rig.surface(&mut dev), rig.surface(&mut dev));
        dev.try_flip(&a).unwrap();
        rig.vblank();
        assert_eq!(dev.try_flip(&b).unwrap(), Some(2));
        rig.tx.delay_us(100 * rig::PERIOD_US);
        assert_eq!(dev.scanout_state(), ScanoutState::Degraded);
        rig.vblank();
        assert_eq!((dev.flip_completed(), dev.scanout_state()), (2, ScanoutState::Live));
        assert_eq!(dev.try_flip(&a).unwrap(), Some(3));
        rig.vblank();
        rig.finish(dev);

        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let (a, b) = (rig.surface(&mut dev), rig.surface(&mut dev));
        dev.try_flip(&a).unwrap();
        rig.vblank();
        dev.try_flip(&b).unwrap();
        rig.vblank();
        assert_eq!(dev.try_flip(&a).unwrap(), Some(3));
        rig.vblank();
        // A method the class does not have stops the window channel, and nothing else.
        dev.scanout_push_raw(&[disp_header(1, 0x0F00), 0]).unwrap();
        assert_eq!(rig.stats().win_exceptions, 1);
        assert_eq!(dev.try_flip(&b).unwrap(), Some(4), "the driver cannot see the stop yet");
        rig.vblank();
        assert_eq!((dev.flip_completed(), dev.scanout_state()), (3, ScanoutState::Live));
        rig.tx.delay_us(3 * rig::PERIOD_US + 1);
        assert_eq!(dev.scanout_state(), ScanoutState::Degraded, "late, and GET is behind PUT");
        assert!(matches!(dev.try_flip(&a), Err(NvError::InvalidArg(_))));
        assert_eq!(rig.scanout(), rig.read_surface(&mut dev, &a), "the screen stays on the last latched surface");
        dev.poll_events().unwrap();
        assert_eq!(dev.fault_va(), None, "the GPFIFO channels run on");
        assert_eq!(rig.release(&mut dev), Ok(false));
        assert_eq!(dev.scanout_state(), ScanoutState::Degraded);
        rig.finish(dev);
    }

    #[test]
    fn silicon_display_layout_requires_its_own_lock() {
        static COMPUTE_ONLY: GspAbiProfile = GspAbiProfile {
            kind: FirmwareAbiKind::SignedRelease { major: 1, minor: 2, patch: 3 },
            silicon_headers_locked: true,
            ..ABI_PROFILE_MOCK
        };
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.abi = &COMPUTE_ONLY;
        let before = rig.tx.with_hw(|hw, _| hw.stats.rpcs);
        assert!(dev.ensure_scanout(rig.mode()).is_err());
        assert_eq!(dev.scanout_state(), ScanoutState::Unavailable(ScanoutRefusal::Unconfirmed));
        assert_eq!(before, rig.tx.with_hw(|hw, _| hw.stats.rpcs), "no display request before the separate lock");
        rig.finish(dev);
    }

    #[test]
    fn firmware_vram_reserved_before_alloc_and_restored_on_its_window() {
        let start = crate::mock_hw::MOCK_VRAM_RESERVED + 3 * 4096 + 16;
        let rig = Rig::with_fb(3, Some(start));
        let mut dev = rig.boot();
        let size = u64::from(rig::W * rig::H * 4);
        let original = rig.scanout();
        assert_eq!(dev.free_vram_bytes(), dev.mock().unwrap().heap.size - (16 + size).next_multiple_of(4096));
        let mut pages = Vec::new();
        while let Ok(ptr) = dev.alloc_vram(4096, 4096) {
            let off = dev.bar1_offset(ptr).unwrap();
            assert!(off + 4096 <= start || off >= start + size);
            pages.push(ptr);
        }
        assert_eq!(dev.free_vram_bytes(), 0);
        for ptr in pages { dev.free_vram(ptr).unwrap(); }
        dev.ensure_scanout(rig.mode()).unwrap();
        let surface = rig.surface(&mut dev);
        dev.try_flip(&surface).unwrap();
        rig.vblank();
        assert_eq!(rig.scanout(), rig.read_surface(&dev, &surface));
        assert_eq!(rig.release(&mut dev), Ok(true));
        assert_eq!(rig.scanout(), original);
        assert_eq!(rig.display(|d| d.armed_and_pending().0), (true, start));
        rig.finish(dev);
    }

    #[test]
    fn full_state_restore_at_ring_jump_preserves_the_next_wrap() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        dev.ensure_scanout(rig.mode()).unwrap();
        let surface = rig.surface(&mut dev);
        for _ in 0..2 {
            loop {
                dev.try_flip(&surface).unwrap();
                rig.vblank();
                let c = dev.mock().unwrap().scanout.chan.as_ref().unwrap();
                if c.put + 10 > c.flip_wrap { break }
            }
            dev.mock_mut().unwrap().scanout.restore_flip(&rig.tx).unwrap();
            rig.vblank();
            let c = dev.mock().unwrap().scanout.chan.as_ref().unwrap();
            assert_eq!(c.pb.read_u32(4 * c.flip_wrap as usize).unwrap(), disp_jump(2 * (WINDOW_STATE_METHODS.len() as u32 + 1)));
            assert_eq!(rig.scanout(), rig.fb_rows());
            assert_eq!(dev.flip_completed(), dev.mock().unwrap().scanout.submitted);
        }
        assert_eq!(rig.stats().win_exceptions, 0);
        rig.finish(dev);
    }

    /// D1, counted: over a whole takeover, flips and release the device saw no core channel
    /// object and no method outside the window class.
    #[test]
    fn takeover_allocates_window_channel_only() {
        let rig = Rig::new(0);
        let mut dev = rig.boot();
        let objects = rig.tx.with_hw(|hw, _| hw.rm_object_count());
        let rpcs = rig.tx.with_hw(|hw, _| hw.stats.rpcs);
        dev.ensure_scanout_with_events(rig.mode(), true).unwrap();
        assert_eq!(rig.tx.with_hw(|hw, _| hw.stats.rpcs) - rpcs, 5, "three allocations and one control, and the wake event's object");
        assert_eq!(rig.tx.with_hw(|hw, _| hw.rm_object_count()), objects + 4);
        assert_eq!(rig.display_classes(), vec![NV01_EVENT, NV04_DISPLAY_COMMON, NVCC70_DISPLAY, NVCC7E_WINDOW_CHANNEL_DMA], "no core channel, no window immediate channel, no capabilities object");
        dev.ensure_scanout_with_events(rig.mode(), true).unwrap();
        assert_eq!(rig.tx.with_hw(|hw, _| hw.stats.rpcs) - rpcs, 5, "a second ensure does nothing");
        let a = rig.surface(&mut dev);
        dev.try_flip(&a).unwrap();
        rig.vblank();
        assert_eq!(rig.release(&mut dev), Ok(true));
        assert_eq!((rig.tx.with_hw(|hw, _| hw.rm_object_count()), rig.stats().win_exceptions), (objects, 0));
        assert_eq!(rig.scanout(), rig.fb_rows(), "the firmware's surface is back on the screen");
        assert!(!rig.stats().scanout_from_vram);
        rig.finish(dev);
    }
}
