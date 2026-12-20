// SPDX-License-Identifier: MIT OR Apache-2.0
//! GB202 NvDisplay 5.0, from os/docs/hw/nvidia/gb202-display.md revision 6.
//! The channel owner supplies isolated memory, establishes RM ownership and
//! verifies latch timing on silicon before recycling scanout buffers.
//! Neither GET catching PUT nor a Begun notification releases the old image.
#![forbid(unsafe_code)]

use crate::gsp_rpc::{le32, le64, GspRpcChannel};
use crate::surface::{SurfaceLayout, MAX_GOB_HEIGHT_LOG2};
use crate::{NvError, NvTransport};
use makepad_os_core::edid::DisplayMode;
pub use crate::gb202_runtime::cursor::{CursorImage, CursorUpdate};
pub use crate::regs::{NV04_DISPLAY_COMMON, NVCA70_DISPLAY, NVCA7D_CORE_CHANNEL_DMA, NVCA7E_WINDOW_CHANNEL_DMA};

pub const NVCA7A_CURSOR_IMM_CHANNEL_PIO: u32 = 0xCA7A;
pub const NVCA7B_WINDOW_IMM_CHANNEL_DMA: u32 = 0xCA7B;

// --- Display DMA. Offsets in packets are bytes, control pointers are dwords. ---

pub const PUT: u32 = 0;
pub const GET: u32 = 4;
pub const DMA_METHOD: u32 = 0;
pub const DMA_JUMP: u32 = 1;
pub const DMA_NONINC_METHOD: u32 = 2;
pub const DMA_SET_SUBDEVICE_MASK: u32 = 3;
pub const DMA_OFFSET_MASK: u32 = 0xFFFC;
pub const DMA_COUNT_MAX: u32 = 0x3FF;
pub const DMA_SUBDEVICE_MASK: u32 = 0xFFF;
pub const DMA_PTR_MAX: u32 = 0x3FFF;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelPbSize {
    KiB4 = 0,
    KiB8 = 1,
    KiB16 = 2,
    KiB32 = 3,
    KiB64 = 4,
}

impl ChannelPbSize {
    pub const fn bytes(self) -> u32 {
        4096 << self as u32
    }

    pub fn dword_index(self, byte_offset: u32) -> Result<u32, NvError> {
        if byte_offset % 4 != 0 || byte_offset >= self.bytes() {
            return Err(NvError::InvalidArg("display DMA byte offset outside the aligned ring"));
        }
        Ok(byte_offset >> 2)
    }

    pub fn byte_offset(self, index: u32) -> Result<u32, NvError> {
        if index >= self.bytes() / 4 {
            return Err(NvError::InvalidArg("display DMA pointer outside the ring"));
        }
        Ok(index << 2)
    }
}

fn method_header(opcode: u32, off: u32, count: usize) -> Result<u32, NvError> {
    if off & !DMA_OFFSET_MASK != 0 || count > DMA_COUNT_MAX as usize
        || (opcode == DMA_METHOD && off / 4 + count as u32 > DMA_PTR_MAX + 1)
    {
        return Err(NvError::InvalidArg("invalid display DMA method offset or count"));
    }
    Ok(opcode << 29 | (count as u32) << 18 | off)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DispPushBuf {
    pub words: Vec<u32>,
}

impl DispPushBuf {
    pub fn new() -> Self {
        Self::default()
    }

    fn emit(&mut self, opcode: u32, off: u32, data: &[u32]) -> Result<&mut Self, NvError> {
        self.words.push(method_header(opcode, off, data.len())?);
        self.words.extend_from_slice(data);
        Ok(self)
    }

    pub fn method(&mut self, off: u32, data: &[u32]) -> Result<&mut Self, NvError> {
        self.emit(DMA_METHOD, off, data)
    }

    pub fn non_inc(&mut self, off: u32, data: &[u32]) -> Result<&mut Self, NvError> {
        self.emit(DMA_NONINC_METHOD, off, data)
    }

    pub fn jump(&mut self, target_byte_off: u32) -> Result<&mut Self, NvError> {
        if target_byte_off & !DMA_OFFSET_MASK != 0 {
            return Err(NvError::InvalidArg("invalid display DMA jump target"));
        }
        self.words.push(DMA_JUMP << 29 | target_byte_off);
        Ok(self)
    }

    pub fn subdevice_mask(&mut self, mask: u32) -> Result<&mut Self, NvError> {
        if mask > DMA_SUBDEVICE_MASK {
            return Err(NvError::InvalidArg("display subdevice mask exceeds 12 bits"));
        }
        self.words.push(DMA_SET_SUBDEVICE_MASK << 29 | mask);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispPacket<'a> {
    Method { off: u32, data: &'a [u32] },
    NonInc { off: u32, data: &'a [u32] },
    Jump(u32),
    SubdeviceMask(u32),
}

/// Inspect the linear stream, retaining packet boundaries without following jumps.
pub fn decode_disp_pushbuf(mut words: &[u32]) -> Result<Vec<DispPacket<'_>>, NvError> {
    let mut packets = Vec::new();
    while let Some((&header, rest)) = words.split_first() {
        words = rest;
        let opcode = header >> 29;
        let off = header & DMA_OFFSET_MASK;
        packets.push(match opcode {
            DMA_METHOD | DMA_NONINC_METHOD => {
                let count = ((header >> 18) & DMA_COUNT_MAX) as usize;
                if header != method_header(opcode, off, count)? || count > words.len() {
                    return Err(NvError::InvalidArg("reserved header bits or truncated display method"));
                }
                let (data, tail) = words.split_at(count);
                words = tail;
                if opcode == DMA_METHOD {
                    DispPacket::Method { off, data }
                } else {
                    DispPacket::NonInc { off, data }
                }
            }
            DMA_JUMP if header == (opcode << 29 | off) => DispPacket::Jump(off),
            DMA_SET_SUBDEVICE_MASK if header & 0x1FFF_FFFF <= DMA_SUBDEVICE_MASK =>
                DispPacket::SubdeviceMask(header & DMA_SUBDEVICE_MASK),
            _ => return Err(NvError::InvalidArg("invalid display DMA command")),
        });
    }
    Ok(packets)
}

// --- Core and Window channel method byte offsets ---

pub mod nvca7d {
    pub const ARMED_BASE: u32 = 0x688000;
    pub const UPDATE: u32 = 0x0200;
    pub const SET_NOTIFIER_CONTROL: u32 = 0x020C;
    pub const SET_CONTROL: u32 = 0x0210;
    pub const SET_INTERLOCK_FLAGS: u32 = 0x0218;
    pub const SET_WINDOW_INTERLOCK_FLAGS: u32 = 0x021C;
    pub const GET_RG_SCAN_LINE: u32 = 0x0220;
    pub const SET_SURFACE_ADDRESS_HI_NOTIFIER: u32 = 0x0260;
    pub const SET_SURFACE_ADDRESS_LO_NOTIFIER: u32 = 0x0264;
    pub const SOR_SET_CONTROL: u32 = 0x0300;
    pub const SOR_STRIDE: u32 = 0x20;
    pub const WINDOW_SET_CONTROL: u32 = 0x1000;
    pub const WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS: u32 = 0x1004;
    pub const WINDOW_SET_WINDOW_USAGE_BOUNDS: u32 = 0x1010;
    pub const WINDOW_SET_PHYSICAL: u32 = 0x1014;
    pub const WINDOW_STRIDE: u32 = 0x80;
    pub const HEAD_SET_PROCAMP: u32 = 0x2000;
    pub const HEAD_SET_CONTROL_OUTPUT_RESOURCE: u32 = 0x2004;
    pub const HEAD_SET_CONTROL: u32 = 0x2008;
    pub const HEAD_SET_PIXEL_CLOCK_FREQUENCY: u32 = 0x200C;
    pub const HEAD_SET_DISPLAY_ID: u32 = 0x2020;
    pub const HEAD_SET_PIXEL_CLOCK_FREQUENCY_MAX: u32 = 0x2028;
    pub const HEAD_SET_HEAD_USAGE_BOUNDS: u32 = 0x2030;
    pub const HEAD_SET_VIEWPORT_POINT_IN: u32 = 0x2048;
    pub const HEAD_SET_VIEWPORT_SIZE_IN: u32 = 0x204C;
    pub const HEAD_SET_VIEWPORT_SIZE_OUT: u32 = 0x2058;
    pub const HEAD_SET_RASTER_SIZE: u32 = 0x2064;
    pub const HEAD_SET_RASTER_SYNC_END: u32 = 0x2068;
    pub const HEAD_SET_RASTER_BLANK_END: u32 = 0x206C;
    pub const HEAD_SET_RASTER_BLANK_START: u32 = 0x2070;
    pub const HEAD_SET_PIXEL_CLOCK_FREQUENCY_HI: u32 = 0x20C0;
    pub const HEAD_SET_PIXEL_CLOCK_FREQUENCY_HI_MAX: u32 = 0x20C4;
    pub const HEAD_SET_MIN_FRAME_IDLE: u32 = 0x2218;
    pub const HEAD_SET_DSC_CONTROL: u32 = 0x22D4;
    pub const HEAD_SET_DSC_PPS_CONTROL: u32 = 0x22D8;
    pub const HEAD_STRIDE: u32 = 0x800;

    pub const RELEASE_ELV: u32 = 1;
    pub const HSYNC_NEGATIVE: u32 = 1 << 2;
    pub const VSYNC_NEGATIVE: u32 = 1 << 3;
    pub const PIXEL_DEPTH_MASK: u32 = 0xF << 4;
    pub const PIXEL_DEPTH_24_444: u32 = 4 << 4;
    pub const NOTIFY_ENABLE: u32 = 1 << 12;
    pub const INTERLOCK_WITH_CORE: u32 = 1 << 16;
    pub const OWNER_NONE: u32 = 0xF;
    pub const RGB_PACKED4BPP: u32 = 1 << 2;
    pub const INPUT_SCALER_TAPS_2: u32 = 1 << 20;
    pub const LAYOUT_PITCH: u32 = 1 << 25;
    pub const LAYOUT_BLOCKLINEAR: u32 = 2 << 25;

    pub const fn interlock_flags(core: bool, cursor_mask: u8) -> u32 {
        (core as u32 * INTERLOCK_WITH_CORE) | cursor_mask as u32
    }
}

pub mod nvca7e {
    pub const UPDATE: u32 = 0x0200;
    pub const SET_SEMAPHORE_ACQUIRE_HI: u32 = 0x0204;
    pub const GET_LINE: u32 = 0x0208;
    pub const SET_SEMAPHORE_CONTROL: u32 = 0x020C;
    pub const SET_SEMAPHORE_ACQUIRE: u32 = 0x0210;
    pub const SET_SEMAPHORE_RELEASE: u32 = 0x0214;
    pub const SET_NOTIFIER_CONTROL: u32 = 0x0220;
    pub const SET_SIZE: u32 = 0x0224;
    pub const SET_STORAGE: u32 = 0x0228;
    pub const SET_PARAMS: u32 = 0x022C;
    pub const SET_PLANAR_STORAGE_0: u32 = 0x0230;
    pub const SET_SEMAPHORE_RELEASE_HI: u32 = 0x023C;
    pub const SET_SURFACE_ADDRESS_HI_BEGUN_SEMAPHORE_ARRAY: u32 = 0x0240;
    pub const SET_SURFACE_ADDRESS_LO_BEGUN_SEMAPHORE_ARRAY: u32 = 0x0244;
    pub const SET_SURFACE_ADDRESS_HI_FINISH_SEMAPHORE_ARRAY: u32 = 0x0248;
    pub const SET_SURFACE_ADDRESS_LO_FINISH_SEMAPHORE_ARRAY: u32 = 0x024C;
    pub const SET_POINT_IN_0: u32 = 0x0290;
    pub const SET_SIZE_IN: u32 = 0x0298;
    pub const SET_SIZE_OUT: u32 = 0x02A4;
    pub const SET_COMPOSITION_CONTROL: u32 = 0x02EC;
    pub const SET_COMPOSITION_CONSTANT_ALPHA: u32 = 0x02F0;
    pub const SET_COMPOSITION_FACTOR_SELECT: u32 = 0x02F4;
    pub const SET_PRESENT_CONTROL: u32 = 0x0308;
    pub const SET_ACQ_SEMAPHORE_VALUE_HI: u32 = 0x030C;
    pub const SET_ACQ_SEMAPHORE_CONTROL: u32 = 0x0330;
    pub const SET_ACQ_SEMAPHORE_VALUE: u32 = 0x0334;
    pub const SET_INTERLOCK_FLAGS: u32 = 0x0370;
    pub const SET_WINDOW_INTERLOCK_FLAGS: u32 = 0x0374;
    pub const SET_SURFACE_ADDRESS_HI_SEMAPHORE: u32 = 0x0640;
    pub const SET_SURFACE_ADDRESS_LO_SEMAPHORE: u32 = 0x0644;
    pub const SET_SURFACE_ADDRESS_HI_ACQ_SEMAPHORE: u32 = 0x0648;
    pub const SET_SURFACE_ADDRESS_LO_ACQ_SEMAPHORE: u32 = 0x064C;
    pub const SET_SURFACE_ADDRESS_HI_NOTIFIER: u32 = 0x0650;
    pub const SET_SURFACE_ADDRESS_LO_NOTIFIER: u32 = 0x0654;
    pub const SET_SURFACE_ADDRESS_HI_ISO_0: u32 = 0x0658;
    pub const SET_SURFACE_ADDRESS_LO_ISO_0: u32 = 0x0670;

    pub const SKIP_ACQ: u32 = 1 << 11;
    pub const STRICT_GEQ: u32 = 2 << 12;
    pub const WRITE_AWAKEN: u32 = 1 << 14;
    pub const PAYLOAD_64BIT: u32 = 1 << 15;
    pub const PITCH_MAX: u32 = 0x1FFF;
    pub const COMPOSITION_BYPASS: u32 = 1 << 16;
    pub const INTERLOCK_WITH_CORE: u32 = 1;
    pub const KIND_BLOCKLINEAR: u32 = 1 << 1;

    pub const fn interlock_flags(core: bool, cursor_mask: u8) -> u32 {
        (core as u32 * INTERLOCK_WITH_CORE) | (cursor_mask as u32) << 1
    }
}

// --- Direct addresses, Core routing and armed state ---

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressTarget {
    Iova = 0,
    PhysicalNvm = 1,
    PhysicalPci = 2,
    PhysicalPciCoherent = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispAddress {
    pub address: u64,
    pub target: AddressTarget,
}

impl DispAddress {
    /// HI, LO for an enabled binding. Only ISO may add KIND to LO.
    pub fn words(self) -> Result<[u32; 2], NvError> {
        if self.address & 15 != 0 {
            return Err(NvError::InvalidArg("display address must be 16-byte aligned"));
        }
        Ok([(self.address >> 32) as u32, self.address as u32 | (self.target as u32) << 2 | 1])
    }
}

/// Disable a previous binding explicitly when a subsequent update omits it.
fn binding(address: Option<DispAddress>) -> Result<[u32; 2], NvError> {
    match address {
        Some(a) => a.words(),
        None => Ok([0, 0]),
    }
}

fn check_head(head: u32) -> Result<(), NvError> {
    if head > 7 {
        return Err(NvError::InvalidArg("invalid CA7D head"));
    }
    Ok(())
}

fn check_window(window: u32) -> Result<(), NvError> {
    if window > 7 {
        return Err(NvError::InvalidArg("invalid CA7E window instance"));
    }
    Ok(())
}

fn sor_method(sor: u32) -> Result<u32, NvError> {
    use nvca7d::*;
    if sor >= (WINDOW_SET_CONTROL - SOR_SET_CONTROL) / SOR_STRIDE {
        return Err(NvError::InvalidArg("invalid CA7D SOR method"));
    }
    Ok(SOR_SET_CONTROL + sor * SOR_STRIDE)
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SorProtocol {
    LvdsCustom = 0,
    SingleTmdsA = 1,
    SingleTmdsB = 2,
    DualTmds = 5,
    DpA = 8,
    DpB = 9,
    HdmiFrl = 0xC,
    Custom = 0xF,
}

impl DispPushBuf {
    /// Explicit SOR changes are separate from replay of firmware's head state.
    pub fn sor_control(
        &mut self, root: &Nvca70AllocParams, sor: u32, owner_mask: u8,
        protocol: SorProtocol, de_sync_polarity: bool, pixel_replicate_mode: u32,
    ) -> Result<&mut Self, NvError> {
        if sor >= root.num_sors || pixel_replicate_mode > 3 {
            return Err(NvError::InvalidArg("invalid CA7D SOR or pixel replication mode"));
        }
        let control = u32::from(owner_mask) | (protocol as u32) << 8
            | u32::from(de_sync_polarity) << 16 | pixel_replicate_mode << 20;
        self.method(sor_method(sor)?, &[control])
    }

    pub fn window_owner(&mut self, window: u32, head: Option<u32>) -> Result<&mut Self, NvError> {
        use nvca7d::*;
        check_window(window)?;
        let owner = match head {
            Some(h) => {
                check_head(h)?;
                h
            }
            None => OWNER_NONE,
        };
        self.method(WINDOW_SET_CONTROL + window * WINDOW_STRIDE, &[owner])
    }

    pub fn window_physical(&mut self, window: u32, mask: u32) -> Result<&mut Self, NvError> {
        check_window(window)?;
        self.method(nvca7d::WINDOW_SET_PHYSICAL + window * nvca7d::WINDOW_STRIDE, &[mask])
    }
}

const HEAD_MIRROR_METHODS: [u32; 18] = [
    nvca7d::HEAD_SET_CONTROL_OUTPUT_RESOURCE,
    nvca7d::HEAD_SET_CONTROL,
    nvca7d::HEAD_SET_PIXEL_CLOCK_FREQUENCY,
    nvca7d::HEAD_SET_DISPLAY_ID,
    nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS,
    nvca7d::HEAD_SET_VIEWPORT_POINT_IN,
    nvca7d::HEAD_SET_VIEWPORT_SIZE_IN,
    nvca7d::HEAD_SET_VIEWPORT_SIZE_OUT,
    nvca7d::HEAD_SET_RASTER_SIZE,
    nvca7d::HEAD_SET_RASTER_SYNC_END,
    nvca7d::HEAD_SET_RASTER_BLANK_END,
    nvca7d::HEAD_SET_RASTER_BLANK_START,
    nvca7d::HEAD_SET_PIXEL_CLOCK_FREQUENCY_HI,
    nvca7d::HEAD_SET_PIXEL_CLOCK_FREQUENCY_MAX,
    nvca7d::HEAD_SET_PIXEL_CLOCK_FREQUENCY_HI_MAX,
    nvca7d::HEAD_SET_MIN_FRAME_IDLE,
    nvca7d::HEAD_SET_DSC_CONTROL,
    nvca7d::HEAD_SET_DSC_PPS_CONTROL,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadMirrorSnapshot {
    head: u32,
    sor: u32,
    pub sor_control: u32,
    pub words: [u32; HEAD_MIRROR_METHODS.len()],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadTiming {
    /// Unadjusted. ADJ1000DIV1001 is retained separately to avoid rounding.
    pub pixel_clock_hz: u64,
    pub adj1000div1001: bool,
    pub hsync_negative: bool,
    pub vsync_negative: bool,
    pub raster_size: [u32; 2],
    pub sync_end: [u32; 2],
    pub blank_end: [u32; 2],
    pub blank_start: [u32; 2],
}

impl HeadTiming {
    /// Full raster including blanking. A 1000/1001 pixel clock stretches
    /// the frame by 1001/1000, applied before rounding to nanoseconds.
    pub fn frame_interval_ns(&self) -> Option<u64> {
        let [w, h] = self.raster_size;
        let pixels = u64::from(w) * u64::from(h);
        let scale = if self.adj1000div1001 { 1_001_000_000 } else { 1_000_000_000 };
        let numerator = pixels.checked_mul(scale)?.checked_add(self.pixel_clock_hz / 2)?;
        let ns = numerator.checked_div(self.pixel_clock_hz)?;
        (ns != 0).then_some(ns)
    }

    /// The raster as a mode, a 1000/1001 clock at its adjusted rate.
    pub fn display_mode(&self) -> DisplayMode {
        let [hsync, vsync] = self.sync_end.map(|end| end + 1);
        let [hbp, vbp] = [0, 1].map(|i| self.blank_end[i].saturating_sub(self.sync_end[i]));
        let [hactive, vactive] = [0, 1].map(|i| self.blank_start[i].saturating_sub(self.blank_end[i]));
        let [hfp, vfp] = [0, 1].map(|i| self.raster_size[i].saturating_sub(self.blank_start[i] + 1));
        let pixel_hz = if self.adj1000div1001 { self.pixel_clock_hz * 1000 / 1001 } else { self.pixel_clock_hz };
        DisplayMode {
            pixel_hz, hactive, hfp, hsync, hbp, vactive, vfp, vsync, vbp,
            hsync_high: !self.hsync_negative, vsync_high: !self.vsync_negative, ..DisplayMode::default()
        }
    }
}

impl HeadMirrorSnapshot {
    /// Use the active SOR reported by RM and a read-only BAR0 accessor before Core allocation.
    pub fn read(head: u32, sor: u32, mut read32: impl FnMut(u32) -> Result<u32, NvError>) -> Result<Self, NvError> {
        check_head(head)?;
        let control = nvca7d::ARMED_BASE + sor_method(sor)?;
        let base = nvca7d::ARMED_BASE + head * nvca7d::HEAD_STRIDE;
        let mut words = [0; HEAD_MIRROR_METHODS.len()];
        for (word, method) in words.iter_mut().zip(HEAD_MIRROR_METHODS) {
            *word = read32(base + method)?;
        }
        Ok(Self { head, sor, sor_control: read32(control)?, words })
    }

    pub fn head(&self) -> u32 {
        self.head
    }

    pub fn sor(&self) -> u32 {
        self.sor
    }

    pub fn timing(&self) -> HeadTiming {
        let [output, _, lo, _, _, _, _, _, size, sync, end, start, hi, ..] = self.words;
        let point = |v: u32| [v & 0x7FFF, (v >> 16) & 0x7FFF];
        HeadTiming {
            pixel_clock_hz: u64::from(hi & 15) << 31 | u64::from(lo & 0x7FFF_FFFF),
            adj1000div1001: lo & (1 << 31) != 0,
            hsync_negative: output & 4 != 0,
            vsync_negative: output & 8 != 0,
            raster_size: [size & 0xFFFF, size >> 16],
            sync_end: point(sync),
            blank_end: point(end),
            blank_start: point(start),
        }
    }

    pub(crate) fn word(&self, method: u32) -> u32 {
        HEAD_MIRROR_METHODS.iter().position(|&m| m == method).map_or(0, |i| self.words[i])
    }

    pub(crate) fn set_word(&mut self, method: u32, word: u32) {
        if let Some(i) = HEAD_MIRROR_METHODS.iter().position(|&m| m == method) {
            self.words[i] = word;
        }
    }

    /// The visible size: the viewport's, else the raster's active part.
    pub(crate) fn viewport(&self) -> (u32, u32) {
        let size = self.word(nvca7d::HEAD_SET_VIEWPORT_SIZE_IN);
        match (size & 0x7FFF, size >> 16 & 0x7FFF) {
            (0, _) | (_, 0) => {
                let t = self.timing();
                (t.blank_start[0].saturating_sub(t.blank_end[0]), t.blank_start[1].saturating_sub(t.blank_end[1]))
            }
            size => size,
        }
    }

    /// The same head with the raster, the clock and the output of a progressive mode, eight bits
    /// per colour and no compression. A mode of another visible size is shown whole and unscaled.
    pub(crate) fn with_mode(&self, mode: &DisplayMode, sor: u32, protocol: SorProtocol) -> Result<Self, NvError> {
        use nvca7d::*;
        let (width, height) = (mode.hsync + mode.hbp + mode.hactive, mode.vsync + mode.vbp + mode.vactive);
        if mode.interlaced || mode.hsync == 0 || mode.vsync == 0 || mode.pixel_hz >> 35 != 0
            || mode.htotal() > 0x7FFF || mode.vtotal() > 0x7FFF
        {
            return Err(NvError::InvalidArg("a display timing CA7D does not take"));
        }
        sor_method(sor)?;
        let point = |x: u32, y: u32| x | y << 16;
        let (lo, hi) = (mode.pixel_hz as u32 & 0x7FFF_FFFF, (mode.pixel_hz >> 31) as u32);
        let mut output = self.word(HEAD_SET_CONTROL_OUTPUT_RESOURCE) & !(HSYNC_NEGATIVE | VSYNC_NEGATIVE | PIXEL_DEPTH_MASK);
        output |= PIXEL_DEPTH_24_444 | if mode.hsync_high { 0 } else { HSYNC_NEGATIVE } | if mode.vsync_high { 0 } else { VSYNC_NEGATIVE };
        let mut head = Self { sor, sor_control: 1 << self.head | (protocol as u32) << 8, ..*self };
        for (method, word) in [
            (HEAD_SET_CONTROL_OUTPUT_RESOURCE, output),
            (HEAD_SET_CONTROL, 0),
            (HEAD_SET_PIXEL_CLOCK_FREQUENCY, lo),
            (HEAD_SET_PIXEL_CLOCK_FREQUENCY_HI, hi),
            (HEAD_SET_PIXEL_CLOCK_FREQUENCY_MAX, lo),
            (HEAD_SET_PIXEL_CLOCK_FREQUENCY_HI_MAX, hi),
            (HEAD_SET_RASTER_SIZE, point(mode.htotal(), mode.vtotal())),
            (HEAD_SET_RASTER_SYNC_END, point(mode.hsync - 1, mode.vsync - 1)),
            (HEAD_SET_RASTER_BLANK_END, point(mode.hsync + mode.hbp - 1, mode.vsync + mode.vbp - 1)),
            (HEAD_SET_RASTER_BLANK_START, point(width - 1, height - 1)),
            (HEAD_SET_MIN_FRAME_IDLE, point((mode.vsync + mode.vbp).max(2), mode.vfp)),
            (HEAD_SET_DSC_CONTROL, 0),
            (HEAD_SET_DSC_PPS_CONTROL, 0),
        ] {
            head.set_word(method, word);
        }
        if (mode.hactive, mode.vactive) != self.viewport() {
            let size = point(mode.hactive, mode.vactive);
            for (method, word) in [(HEAD_SET_VIEWPORT_POINT_IN, 0), (HEAD_SET_VIEWPORT_SIZE_IN, size), (HEAD_SET_VIEWPORT_SIZE_OUT, size)] {
                head.set_word(method, word);
            }
        }
        Ok(head)
    }

    /// The head and its output, as the methods that arm them.
    pub(crate) fn arm(&self, pb: &mut DispPushBuf) -> Result<(), NvError> {
        for (method, word) in HEAD_MIRROR_METHODS.into_iter().zip(self.words) {
            pb.method(method + self.head * nvca7d::HEAD_STRIDE, &[word])?;
        }
        pb.method(sor_method(self.sor)?, &[self.sor_control])?;
        Ok(())
    }

    /// The same head over another SOR.
    pub(crate) fn on_sor(&self, sor: u32) -> Result<Self, NvError> {
        sor_method(sor)?;
        Ok(Self { sor, ..*self })
    }

    /// The same head without an output: no monitor, no owner on the SOR.
    pub(crate) fn detached(&self) -> Self {
        let mut head = Self { sor_control: 0, ..*self };
        head.set_word(nvca7d::HEAD_SET_DISPLAY_ID, 0);
        head
    }

    /// Replay without reconstructing the words from the decoded timing. Pair
    /// this UPDATE with a Core-interlocked Window flip. Allow pitch and block
    /// layouts, two input taps and no scaling for a packed four-byte surface.
    pub fn replay(
        &self, window: u32, max_pixels_per_line: u32, notifier: Option<DispAddress>,
    ) -> Result<DispPushBuf, NvError> {
        use nvca7d::*;
        check_window(window)?;
        if !(1..=0x7FFF).contains(&max_pixels_per_line) {
            return Err(NvError::InvalidArg("invalid CA7D window fetch width"));
        }
        let mut pb = DispPushBuf::new();
        pb.method(SET_SURFACE_ADDRESS_HI_NOTIFIER, &binding(notifier)?)?;
        pb.method(SET_NOTIFIER_CONTROL, &[if notifier.is_some() { NOTIFY_ENABLE } else { 0 }])?;
        self.arm(&mut pb)?;
        let stride = window * WINDOW_STRIDE;
        pb.window_owner(window, Some(self.head))?;
        pb.method(WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS + stride, &[RGB_PACKED4BPP])?;
        pb.method(WINDOW_SET_WINDOW_USAGE_BOUNDS + stride, &[max_pixels_per_line | INPUT_SCALER_TAPS_2])?;
        pb.method(SET_INTERLOCK_FLAGS, &[0, 1 << window])?;
        pb.method(UPDATE, &[0])?;
        Ok(pb)
    }
}

/// Allow both the native block-linear window and the pitch firmware framebuffer
/// (LAYOUT = PITCH_BLOCKLINEAR) throughout handover and modesets.
pub(crate) fn window_fetch_bound(usage: u32, width: u32) -> u32 {
    const MAX_PIXELS: u32 = 0x7FFF;
    let layout = nvca7d::LAYOUT_PITCH | nvca7d::LAYOUT_BLOCKLINEAR;
    usage & !(MAX_PIXELS | layout) | (usage & MAX_PIXELS).max(width.min(MAX_PIXELS))
}

// --- Unscaled packed RGB Window flip ---

/// Takes the window's surface away, together with the Core update it is interlocked with.
pub(crate) fn window_off() -> Result<DispPushBuf, NvError> {
    use nvca7e::*;
    let mut pb = DispPushBuf::new();
    pb.method(SET_SURFACE_ADDRESS_HI_ISO_0, &[0])?;
    pb.method(SET_SURFACE_ADDRESS_LO_ISO_0, &[0])?;
    pb.method(SET_SURFACE_ADDRESS_HI_NOTIFIER, &[0, 0])?;
    pb.method(SET_SURFACE_ADDRESS_HI_SEMAPHORE, &[0, 0])?;
    pb.method(SET_SURFACE_ADDRESS_HI_ACQ_SEMAPHORE, &[0, 0])?;
    pb.method(SET_SEMAPHORE_CONTROL, &[SKIP_ACQ])?;
    pb.method(SET_INTERLOCK_FLAGS, &[interlock_flags(true, 0), 0])?;
    pb.method(UPDATE, &[0])?;
    Ok(pb)
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowFormat {
    X8R8G8B8 = 0xE6,
    A8R8G8B8 = 0xCF,
    X8B8G8R8 = 0xF9,
    A8B8G8R8 = 0xD5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowFlip {
    pub surface: DispAddress,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: WindowFormat,
    pub layout: SurfaceLayout,
    pub notifier: Option<DispAddress>,
    pub release: Option<(DispAddress, u64)>,
    pub interlock_core: bool,
}

impl WindowFlip {
    /// Include KIND both when arming a surface and when checking the armed mirror.
    pub fn iso_words(&self) -> Result<[u32; 2], NvError> {
        let [hi, mut lo] = self.surface.words()?;
        if let SurfaceLayout::BlockLinear { .. } = self.layout {
            lo |= nvca7e::KIND_BLOCKLINEAR;
        }
        Ok([hi, lo])
    }

    /// A completed surface, including firmware restore.
    pub fn pushbuf(&self) -> Result<DispPushBuf, NvError> {
        self.pushbuf_after(None)
    }

    /// The dedicated acquire binding reads the producer's coherent semaphore.
    /// The window's own semaphore signals the display reader's retirement.
    pub fn pushbuf_after(&self, acquire: Option<(DispAddress, u64)>) -> Result<DispPushBuf, NvError> {
        use nvca7e::*;
        if !(1..=0xFFFF).contains(&self.width) || !(1..=0xFFFF).contains(&self.height) {
            return Err(NvError::InvalidArg("invalid CA7E window dimensions"));
        }
        if self.pitch % 64 != 0 || self.pitch < self.width * 4 || self.pitch >> 6 > PITCH_MAX {
            return Err(NvError::InvalidArg("invalid CA7E packed RGB pitch"));
        }
        let [hi, lo] = self.iso_words()?;
        let storage = match self.layout {
            SurfaceLayout::Pitch => 0,
            SurfaceLayout::BlockLinear { gob_height_log2 } if gob_height_log2 <= MAX_GOB_HEIGHT_LOG2 => u32::from(gob_height_log2),
            _ => return Err(NvError::InvalidArg("invalid CA7E block height")),
        };
        let extent = self.layout.byte_len(self.pitch, self.height);
        if self.surface.address.checked_add(extent - 1).is_none() {
            return Err(NvError::InvalidArg("CA7E surface crosses the address limit"));
        }
        let notifier = binding(self.notifier)?;
        let semaphore = binding(self.release.map(|(address, _)| address))?;
        let size = self.height << 16 | self.width;
        let mut pb = DispPushBuf::new();
        pb.method(SET_SURFACE_ADDRESS_HI_ISO_0, &[hi])?;
        pb.method(SET_SURFACE_ADDRESS_LO_ISO_0, &[lo])?;
        pb.method(SET_SIZE, &[size, storage, self.format as u32, self.pitch >> 6])?;
        pb.method(SET_POINT_IN_0, &[0])?;
        pb.method(SET_SIZE_IN, &[size])?;
        pb.method(SET_SIZE_OUT, &[size])?;
        // Bypass composition: constant alpha 0, SRC_COLOR_MATCH = ONE (0x1), matching physical GB202 armed state.
        pb.method(SET_COMPOSITION_CONTROL, &[COMPOSITION_BYPASS, 0, 1])?;
        pb.method(SET_PRESENT_CONTROL, &[1])?; // Non-tearing, one refresh interval.
        pb.method(SET_SURFACE_ADDRESS_HI_NOTIFIER, &notifier)?;
        pb.method(SET_NOTIFIER_CONTROL, &[0])?;
        pb.method(SET_SURFACE_ADDRESS_HI_SEMAPHORE, &semaphore)?;
        pb.method(SET_SURFACE_ADDRESS_HI_ACQ_SEMAPHORE, &binding(acquire.map(|(addr, _)| addr))?)?;
        let mut control = PAYLOAD_64BIT;
        if self.release.is_some() { control |= WRITE_AWAKEN; }
        if let Some((_, value)) = acquire {
            control |= STRICT_GEQ;
            pb.method(SET_ACQ_SEMAPHORE_VALUE_HI, &[(value >> 32) as u32])?;
            pb.method(SET_ACQ_SEMAPHORE_CONTROL, &[PAYLOAD_64BIT | STRICT_GEQ, value as u32])?;
            // The common acquire shares the release address. Its initial value is zero.
            pb.method(SET_SEMAPHORE_ACQUIRE_HI, &[0])?;
            pb.method(SET_SEMAPHORE_ACQUIRE, &[0])?;
        } else {
            control |= SKIP_ACQ;
        }
        pb.method(SET_SEMAPHORE_CONTROL, &[control])?;
        if let Some((_, payload)) = self.release {
            pb.method(SET_SEMAPHORE_RELEASE_HI, &[(payload >> 32) as u32])?;
            pb.method(SET_SEMAPHORE_RELEASE, &[payload as u32])?;
        }
        pb.method(SET_INTERLOCK_FLAGS, &[interlock_flags(self.interlock_core, 0), 0])?;
        pb.method(UPDATE, &[0])?;
        Ok(pb)
    }
}

// --- NV_DISP_NOTIFIER ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifierStatus {
    NotBegun,
    Begun,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlipType {
    NonTearing,
    Immediate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispNotifier {
    pub present_count: u8,
    pub field: bool,
    pub flip_type: FlipType,
    pub status: NotifierStatus,
    pub timestamp: u64,
}

impl DispNotifier {
    pub fn arm_not_begun(record: &mut [u8; 16]) {
        record.fill(0);
    }

    pub fn parse(record: &[u8]) -> Result<Self, NvError> {
        if record.len() != 16 {
            return Err(NvError::InvalidArg("invalid NV_DISP_NOTIFIER length"));
        }
        let word = le32(record, 0);
        let status = match word >> 30 {
            0 => NotifierStatus::NotBegun,
            1 => NotifierStatus::Begun,
            2 => NotifierStatus::Finished,
            _ => return Err(NvError::InvalidArg("reserved NV_DISP_NOTIFIER status")),
        };
        Ok(Self {
            present_count: word as u8,
            field: word & 0x100 != 0,
            flip_type: if word & 0x200 == 0 { FlipType::NonTearing } else { FlipType::Immediate },
            status,
            timestamp: le64(record, 8),
        })
    }
}

// --- R570.144 RM parameter blocks, excluding RPC headers ---

pub const GET_STATIC_INFO: u32 = 0x2080_0A01;
pub const WRITE_INST_MEM: u32 = 0x2080_0A49;
pub const CHANNEL_PUSHBUFFER: u32 = 0x2080_0A58;
pub const GET_NUM_HEADS: u32 = 0x730102;
pub const GET_SUPPORTED: u32 = 0x730107;
pub const GET_CONNECT_STATE: u32 = 0x730108;
pub const GET_ACTIVE: u32 = 0x73010C;
pub const GET_CONNECTOR_DATA: u32 = 0x730250;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispStaticInfo {
    pub fe_hw_sys_cap: u32,
    pub window_present_mask: u32,
    pub fb_remapper_enabled: bool,
    pub num_heads: u32,
    pub i2c_port: u32,
    pub internal_disp_active_mask: u32,
    pub embedded_display_port_mask: u32,
    pub external_mux_supported: bool,
    pub internal_mux_supported: bool,
    pub num_disp_channels: u32,
}

impl DispStaticInfo {
    pub fn parse(p: &[u8]) -> Result<Self, NvError> {
        if p.len() != 36 {
            return Err(NvError::FirmwareBad("invalid DISPLAY_GET_STATIC_INFO length"));
        }
        let flag = |offset: usize| match p[offset] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(NvError::FirmwareBad("invalid DISPLAY_GET_STATIC_INFO boolean")),
        };
        Ok(Self {
            fe_hw_sys_cap: le32(p, 0),
            window_present_mask: le32(p, 4),
            fb_remapper_enabled: flag(8)?,
            num_heads: le32(p, 12),
            i2c_port: le32(p, 16),
            internal_disp_active_mask: le32(p, 20),
            embedded_display_port_mask: le32(p, 24),
            external_mux_supported: flag(28)?,
            internal_mux_supported: flag(29)?,
            num_disp_channels: le32(p, 32),
        })
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddrSpace {
    Sysmem = 1,
    Fbmem = 2,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuCacheAttr {
    Cached = 0,
    Uncached = 1,
    WriteCombined = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispInstMemParams {
    pub phys_addr: u64,
    pub size: u64,
    pub addr_space: AddrSpace,
    pub cpu_cache_attr: CpuCacheAttr,
}

impl DispInstMemParams {
    pub fn encode(self) -> Result<[u8; 24], NvError> {
        if self.phys_addr % 8 != 0 || self.size == 0 || self.size % 8 != 0
            || (self.addr_space == AddrSpace::Fbmem && self.phys_addr % 0x10000 != 0)
            || self.phys_addr.checked_add(self.size - 1).is_none()
        {
            return Err(NvError::InvalidArg("invalid display instance memory extent"));
        }
        let mut p = [0; 24];
        p[..8].copy_from_slice(&self.phys_addr.to_le_bytes());
        p[8..16].copy_from_slice(&self.size.to_le_bytes());
        p[16..20].copy_from_slice(&(self.addr_space as u32).to_le_bytes());
        p[20..].copy_from_slice(&(self.cpu_cache_attr as u32).to_le_bytes());
        Ok(p)
    }
}

/// SYSTEM queries on NV04_DISPLAY_COMMON. Only GET_CONNECT_STATE may
/// overwrite its input display mask in the reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispQuery {
    NumHeads { flags: u32 },
    Supported,
    ConnectState { flags: u32, display_mask: u32 },
    Active { head: u32, flags: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispReply {
    NumHeads(u32),
    Supported { display_mask: u32, display_mask_ddc: u32 },
    ConnectState { display_mask: u32, retry_time_ms: u32 },
    Active { display_id: u32 },
}

impl DispQuery {
    fn layout(self) -> (u32, usize) {
        match self {
            Self::NumHeads { .. } => (GET_NUM_HEADS, 12),
            Self::Supported => (GET_SUPPORTED, 12),
            Self::ConnectState { .. } => (GET_CONNECT_STATE, 16),
            Self::Active { .. } => (GET_ACTIVE, 16),
        }
    }

    /// The control ID and the exact in/out parameter block, output fields zeroed.
    pub fn request(self, subdevice: u32) -> Result<(u32, Vec<u8>), NvError> {
        let (cmd, bytes) = self.layout();
        let mut p = vec![0; bytes];
        p[..4].copy_from_slice(&subdevice.to_le_bytes());
        match self {
            Self::Supported => {}
            Self::NumHeads { flags } => {
                if flags > 1 {
                    return Err(NvError::InvalidArg("invalid GET_NUM_HEADS client flag"));
                }
                p[4..8].copy_from_slice(&flags.to_le_bytes());
            }
            Self::ConnectState { flags, display_mask } => {
                if flags & !0x73 != 0 || flags & 3 == 3 {
                    return Err(NvError::InvalidArg("invalid GET_CONNECT_STATE flags or method"));
                }
                p[4..8].copy_from_slice(&flags.to_le_bytes());
                p[8..12].copy_from_slice(&display_mask.to_le_bytes());
            }
            Self::Active { head, flags } => {
                check_head(head)?;
                p[4..8].copy_from_slice(&head.to_le_bytes());
                p[8..12].copy_from_slice(&flags.to_le_bytes());
            }
        }
        Ok((cmd, p))
    }

    pub fn parse_reply(self, subdevice: u32, p: &[u8]) -> Result<DispReply, NvError> {
        if p.len() != self.layout().1 || le32(p, 0) != subdevice {
            return Err(NvError::FirmwareBad("invalid display query length or subdevice"));
        }
        Ok(match self {
            Self::NumHeads { flags } | Self::ConnectState { flags, .. } if le32(p, 4) != flags =>
                return Err(NvError::FirmwareBad("display query reply flags mismatch")),
            Self::NumHeads { .. } => DispReply::NumHeads(le32(p, 8)),
            Self::Supported => DispReply::Supported { display_mask: le32(p, 4), display_mask_ddc: le32(p, 8) },
            Self::ConnectState { .. } => DispReply::ConnectState { display_mask: le32(p, 8), retry_time_ms: le32(p, 12) },
            Self::Active { head, flags } => {
                if le32(p, 4) != head || le32(p, 8) != flags {
                    return Err(NvError::FirmwareBad("GET_ACTIVE reply head or flags mismatch"));
                }
                DispReply::Active { display_id: le32(p, 12) }
            }
        })
    }
}

/// NVCA70_ALLOCATION_PARAMETERS is an output block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nvca70AllocParams {
    pub num_heads: u32,
    pub num_sors: u32,
    pub num_dsis: u32,
}

impl Nvca70AllocParams {
    pub const REQUEST: [u8; 12] = [0; 12];

    pub fn parse(p: &[u8]) -> Result<Self, NvError> {
        if p.len() != Self::REQUEST.len() {
            return Err(NvError::FirmwareBad("invalid NVCA70 allocation reply length"));
        }
        Ok(Self { num_heads: le32(p, 0), num_sors: le32(p, 4), num_dsis: le32(p, 8) })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispChannel {
    Core,
    Window(u32),
    WindowImmediate(u32),
    CursorImmediate(u32),
}

impl DispChannel {
    pub fn class(self) -> u32 {
        match self {
            Self::Core => NVCA7D_CORE_CHANNEL_DMA,
            Self::Window(_) => NVCA7E_WINDOW_CHANNEL_DMA,
            Self::WindowImmediate(_) => NVCA7B_WINDOW_IMM_CHANNEL_DMA,
            Self::CursorImmediate(_) => NVCA7A_CURSOR_IMM_CHANNEL_PIO,
        }
    }

    fn instance(self) -> Result<u32, NvError> {
        match self {
            Self::Core => Ok(0),
            Self::Window(w) | Self::WindowImmediate(w) => {
                check_window(w)?;
                Ok(w)
            }
            Self::CursorImmediate(h) => {
                check_head(h)?;
                Ok(h)
            }
        }
    }

    /// BAR0 reserves 32 USERD slots per window class. GB202 allocates windows 0..7.
    pub fn userd_base(self) -> Result<u32, NvError> {
        match self {
            Self::Core => Ok(0x680000),
            Self::Window(w) if w < 32 => Ok(0x690000 + w * 0x1000),
            Self::WindowImmediate(w) if w < 32 => Ok(0x6B0000 + w * 0x1000),
            Self::CursorImmediate(h) if h < 8 => Ok(0x6D8000 + h * 0x1000),
            _ => Err(NvError::InvalidArg("invalid display USERD instance")),
        }
    }

    pub fn userd_size(self) -> u32 {
        if self == Self::Core { 0x10000 } else { 0x1000 }
    }

    /// BAR0 offsets of the DWORD PUT and GET registers. Cursor uses PIO.
    pub fn dma_registers(self) -> Result<(u32, u32), NvError> {
        if matches!(self, Self::CursorImmediate(_)) {
            return Err(NvError::InvalidArg("no DMA registers on display PIO channel"));
        }
        let base = self.userd_base()?;
        Ok((base + PUT, base + GET))
    }
}

// Both blocks select the first subdevice by bit, unlike NV04_DISPLAY_COMMON.
const SUBDEVICE_ID: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispChannelDmaAllocParams {
    pub channel: DispChannel,
    pub h_object_buffer: u32,
    pub h_object_notify: u32,
    pub offset: u32,
    pub flags: u32,
    pub pb_size: ChannelPbSize,
}

impl DispChannelDmaAllocParams {
    /// NV50VAIO_CHANNELDMA_ALLOCATION_PARAMETERS. The initial offset is bytes.
    pub fn encode(self) -> Result<[u8; 40], NvError> {
        if matches!(self.channel, DispChannel::CursorImmediate(_)) {
            return Err(NvError::InvalidArg("cursor requires display PIO allocation"));
        }
        let instance = self.channel.instance()?;
        self.pb_size.dword_index(self.offset)?;
        let mut p = [0; 40];
        p[..4].copy_from_slice(&instance.to_le_bytes());
        p[4..8].copy_from_slice(&self.h_object_buffer.to_le_bytes());
        p[8..12].copy_from_slice(&self.h_object_notify.to_le_bytes());
        p[12..16].copy_from_slice(&self.offset.to_le_bytes());
        // pControl at 16..24 stays zero across GSP RPC.
        p[24..28].copy_from_slice(&self.flags.to_le_bytes());
        p[28..32].copy_from_slice(&(self.pb_size as u32).to_le_bytes());
        p[32..36].copy_from_slice(&SUBDEVICE_ID.to_le_bytes());
        Ok(p)
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PBTargetAperture {
    Iova = 0,
    PhysNvm = 1,
    PhysPci = 2,
    PhysPciCoherent = 3,
}

/// INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER on the R570 subdevice. The byte limit
/// is inclusive. PIO uses an invalid binding with no backing pushbuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispChannelPushbuffer {
    pub channel: DispChannel,
    pub address_space: AddrSpace,
    pub physical_addr: u64,
    pub limit: u64,
    pub cache_snoop: bool,
    pub target: PBTargetAperture,
    pub pb_size: ChannelPbSize,
}

impl DispChannelPushbuffer {
    fn validate(self) -> Result<u32, NvError> {
        let instance = self.channel.instance()?;
        if matches!(self.channel, DispChannel::CursorImmediate(_)) {
            if self.physical_addr != 0 || self.limit != 0 {
                return Err(NvError::InvalidArg("cursor PIO has no display pushbuffer"));
            }
            return Ok(instance);
        }
        if self.physical_addr % 4096 != 0 || self.limit < u64::from(self.pb_size.bytes() - 1)
            || self.physical_addr.checked_add(self.limit).is_none()
        {
            return Err(NvError::InvalidArg("invalid display pushbuffer extent"));
        }
        let physical = match (self.address_space, self.cache_snoop) {
            (AddrSpace::Fbmem, false) => PBTargetAperture::PhysNvm,
            (AddrSpace::Sysmem, false) => PBTargetAperture::PhysPci,
            (AddrSpace::Sysmem, true) => PBTargetAperture::PhysPciCoherent,
            (AddrSpace::Fbmem, true) => return Err(NvError::InvalidArg("display VRAM cannot snoop")),
        };
        if self.target != physical && self.target != PBTargetAperture::Iova {
            return Err(NvError::InvalidArg("display pushbuffer aperture mismatch"));
        }
        Ok(instance)
    }

    pub fn encode(self) -> Result<[u8; 56], NvError> {
        let instance = self.validate()?;
        let mut p = [0; 56];
        p[..4].copy_from_slice(&(self.address_space as u32).to_le_bytes());
        p[8..16].copy_from_slice(&self.physical_addr.to_le_bytes());
        p[16..24].copy_from_slice(&self.limit.to_le_bytes());
        p[24..28].copy_from_slice(&u32::from(self.cache_snoop).to_le_bytes());
        p[28..32].copy_from_slice(&self.channel.class().to_le_bytes());
        p[32..36].copy_from_slice(&instance.to_le_bytes());
        p[36] = u8::from(!matches!(self.channel, DispChannel::CursorImmediate(_)));
        p[40..44].copy_from_slice(&(self.target as u32).to_le_bytes());
        p[44..48].copy_from_slice(&(self.pb_size as u32).to_le_bytes());
        p[48..52].copy_from_slice(&SUBDEVICE_ID.to_le_bytes());
        Ok(p)
    }

    pub fn parse(p: &[u8]) -> Result<Self, NvError> {
        if p.len() != 56 || le32(p, 48) != SUBDEVICE_ID {
            return Err(NvError::FirmwareBad("invalid display pushbuffer length or subdevice"));
        }
        let instance = le32(p, 32);
        let channel = match (le32(p, 28), p[36]) {
            (NVCA7D_CORE_CHANNEL_DMA, 1) if instance == 0 => DispChannel::Core,
            (NVCA7E_WINDOW_CHANNEL_DMA, 1) => DispChannel::Window(instance),
            (NVCA7B_WINDOW_IMM_CHANNEL_DMA, 1) => DispChannel::WindowImmediate(instance),
            (NVCA7A_CURSOR_IMM_CHANNEL_PIO, 0) => DispChannel::CursorImmediate(instance),
            _ => return Err(NvError::FirmwareBad("invalid display pushbuffer channel or valid bit")),
        };
        let binding = Self {
            channel,
            address_space: match le32(p, 0) {
                1 => AddrSpace::Sysmem,
                2 => AddrSpace::Fbmem,
                _ => return Err(NvError::FirmwareBad("invalid display address space")),
            },
            physical_addr: le64(p, 8),
            limit: le64(p, 16),
            cache_snoop: match le32(p, 24) {
                0 => false,
                1 => true,
                _ => return Err(NvError::FirmwareBad("invalid display cache snoop")),
            },
            target: match le32(p, 40) {
                0 => PBTargetAperture::Iova,
                1 => PBTargetAperture::PhysNvm,
                2 => PBTargetAperture::PhysPci,
                3 => PBTargetAperture::PhysPciCoherent,
                _ => return Err(NvError::FirmwareBad("invalid display pushbuffer aperture")),
            },
            pb_size: match le32(p, 44) {
                0 => ChannelPbSize::KiB4,
                1 => ChannelPbSize::KiB8,
                2 => ChannelPbSize::KiB16,
                3 => ChannelPbSize::KiB32,
                4 => ChannelPbSize::KiB64,
                _ => return Err(NvError::FirmwareBad("invalid display pushbuffer size")),
            },
        };
        binding.validate().map_err(|_| NvError::FirmwareBad("invalid display pushbuffer binding"))?;
        Ok(binding)
    }

    /// Allocate Core first, then each Window. The caller owns the root and
    /// backing memory and must keep them live until the channel is freed.
    pub fn allocate<T: NvTransport>(
        self, rpc: &mut GspRpcChannel<'_, T>, client: u32, subdevice: u32, root: u32, handle: u32,
    ) -> Result<Vec<u8>, NvError> {
        if rpc.abi() != &crate::regs::ABI_PROFILE_R570_144 {
            return Err(NvError::InvalidArg("GB202 display channels require R570.144"));
        }
        let bind = self.encode()?;
        let mut pio = [0; 16];
        let dma;
        let params: &[u8] = if let DispChannel::CursorImmediate(head) = self.channel {
            pio[..4].copy_from_slice(&head.to_le_bytes());
            &pio
        } else {
            dma = DispChannelDmaAllocParams {
                channel: self.channel, h_object_buffer: 0, h_object_notify: 0,
                offset: 0, flags: 0, pb_size: self.pb_size,
            }.encode()?;
            &dma
        };
        let reply = rpc.rm_control(client, subdevice, CHANNEL_PUSHBUFFER, &bind)?;
        if Self::parse(&reply)? != self {
            return Err(NvError::FirmwareBad("display pushbuffer reply mismatch"));
        }
        rpc.rm_alloc(client, root, handle, self.channel.class(), params)
    }
}

// --- The output's connector and its modes, for the layer above ---

const CONNECTOR_DP: u32 = 0x46;
const CONNECTOR_HDMI_A: u32 = 0x61;

/// The first connector `GET_CONNECTOR_DATA` lists for a display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Connector {
    pub index: u32,
    pub kind: u32,
}

impl Connector {
    pub fn request(display_id: u32) -> [u8; 72] {
        let mut p = [0; 72];
        p[4..8].copy_from_slice(&display_id.to_le_bytes());
        p
    }

    pub fn parse(reply: &[u8], display_id: u32) -> Option<Self> {
        (reply.len() == 72 && le32(reply, 4) == display_id && (1..=4).contains(&le32(reply, 0x10)))
            .then(|| Self { index: le32(reply, 0x14), kind: le32(reply, 0x18) })
    }

    /// The output's name as display stacks number them: the connector's kind, then its place
    /// among `all` connectors of that kind. `dp`: the link the firmware lit, which names a
    /// connector RM does not describe.
    pub fn name(own: Option<Self>, all: &[Self], dp: bool) -> String {
        let kind = match own.map(|c| c.kind) {
            Some(CONNECTOR_HDMI_A) => "HDMI-A",
            Some(CONNECTOR_DP) => "DP",
            _ if dp => "DP",
            _ => "HDMI-A",
        };
        let ordinal = own.map_or(1, |own| {
            let mut lower: Vec<u32> = all.iter().filter(|c| c.kind == own.kind && c.index < own.index).map(|c| c.index).collect();
            lower.sort_unstable();
            lower.dedup();
            lower.len() + 1
        });
        format!("{kind}-{ordinal}")
    }
}

/// One mode of the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanoutMode {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub frame_period_ns: u64,
}

impl ScanoutMode {
    pub fn of(mode: &DisplayMode) -> Self {
        let raster = u64::from(mode.htotal()) * u64::from(mode.vtotal());
        let frame_period_ns = (raster * 1_000_000_000 + mode.pixel_hz / 2).checked_div(mode.pixel_hz).unwrap_or(0);
        Self { width: mode.hactive, height: mode.vactive, refresh_mhz: mode.refresh_mhz(), frame_period_ns }
    }
}

/// The monitor on the output, and every mode the output can be switched to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayInventory {
    /// `HDMI-A-1`, `DP-2`.
    pub connector: String,
    /// The GPU's PCI address, `ssss:bb:dd.f`.
    pub bus: String,
    pub monitor: String,
    /// The EDID's fingerprint, 0 without one.
    pub fingerprint: u64,
    pub active: ScanoutMode,
    /// The monitor's preferred mode, where the output can show it.
    pub native: Option<ScanoutMode>,
    /// Largest first, then fastest. The active mode is one of them.
    pub modes: Vec<ScanoutMode>,
}

/// What setting up the scanout does beyond keeping the firmware's mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayPolicy {
    /// Lights the monitor's fastest mode of the firmware's size.
    pub auto_fastest: bool,
    /// Configures an HDMI FRL link once without training it, on a detached head, and logs
    /// what RM and the monitor answer.
    pub frl_diagnostic: bool,
}

/// How a request for another mode ended. A picture is on the monitor in every case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModesetOutcome {
    /// The monitor shows the mode.
    Applied(ScanoutMode),
    /// Nothing was touched: the output does not take that mode now.
    Refused(String),
    /// The monitor did not follow and shows this mode again: the one before, else the firmware's.
    RolledBack(ScanoutMode, String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widened_dma_packets_round_trip_without_following_jumps() -> Result<(), NvError> {
        let mut pb = DispPushBuf::new();
        pb.method(0xFFF8, &[1, 2])?.non_inc(0xFFFC, &[3, 4])?
            .jump(0xFFFC)?.subdevice_mask(0xFFF)?.jump(0)?.method(0, &[])?;
        assert_eq!(pb.words, [
            0x0008_FFF8, 1, 2, 0x4008_FFFC, 3, 4, 0x2000_FFFC, 0x6000_0FFF, 0x2000_0000, 0,
        ]);
        assert_eq!(decode_disp_pushbuf(&pb.words)?, [
            DispPacket::Method { off: 0xFFF8, data: &[1, 2] },
            DispPacket::NonInc { off: 0xFFFC, data: &[3, 4] },
            DispPacket::Jump(0xFFFC),
            DispPacket::SubdeviceMask(0xFFF),
            DispPacket::Jump(0),
            DispPacket::Method { off: 0, data: &[] },
        ]);
        let mut max = DispPushBuf::new();
        max.non_inc(0xFFFC, &[0; 1023])?;
        assert_eq!(max.words[0], 0x4FFC_FFFC);
        assert_eq!(decode_disp_pushbuf(&max.words)?.len(), 1);
        Ok(())
    }

    #[test]
    fn dma_rejects_bad_offsets_counts_and_reserved_bits() {
        let mut pb = DispPushBuf::new();
        for off in [1, 0xFFFF, 0x10000, u32::MAX] {
            assert!(pb.method(off, &[1]).is_err());
            assert!(pb.non_inc(off, &[1]).is_err());
            assert!(pb.jump(off).is_err());
        }
        assert!(pb.subdevice_mask(0x1000).is_err());
        assert!(pb.method(0, &[1; 1024]).is_err());
        assert!(pb.method(0xFFFC, &[1, 2]).is_err());
        assert!(pb.words.is_empty());
        for word in [
            1, 0x10000, 0x1000_0000, 0x2001_0000, 0x2000_0002, 0x6000_1000, 0x8000_0000, u32::MAX,
        ] {
            assert!(decode_disp_pushbuf(&[word]).is_err());
        }
        assert!(decode_disp_pushbuf(&[0x4008_0000, 0]).is_err());
        assert!(decode_disp_pushbuf(&[0x0008_FFFC, 0, 1]).is_err());
    }

    // Expand incrementing packets so tests check the actual destination of every word.
    fn writes(pb: &DispPushBuf) -> Result<Vec<(u32, u32)>, NvError> {
        let mut pairs = Vec::new();
        for packet in decode_disp_pushbuf(&pb.words)? {
            let DispPacket::Method { off, data } = packet else {
                return Err(NvError::InvalidArg("expected only incrementing display writes"));
            };
            for (i, &v) in data.iter().enumerate() {
                pairs.push((off + 4 * i as u32, v));
            }
        }
        Ok(pairs)
    }

    const NOTIFY: DispAddress = DispAddress {
        address: 0x1234_5678_9ABC_DEF0,
        target: AddressTarget::PhysicalPciCoherent,
    };

    #[test]
    fn frame_interval_uses_raster_totals_and_clock_adjustment() -> Result<(), NvError> {
        let snapshot = HeadMirrorSnapshot::read(0, 0, |off| Ok(match off - nvca7d::ARMED_BASE {
            nvca7d::HEAD_SET_RASTER_SIZE => 2200 | (1125 << 16),
            nvca7d::HEAD_SET_PIXEL_CLOCK_FREQUENCY => 148_500_000 | (1 << 31),
            _ => 0,
        }))?;
        let mut timing = snapshot.timing();
        assert_eq!(timing.frame_interval_ns(), Some(16_683_333));
        timing.adj1000div1001 = false;
        assert_eq!(timing.frame_interval_ns(), Some(16_666_667));
        timing.pixel_clock_hz *= 2;
        assert_eq!(timing.frame_interval_ns(), Some(8_333_333));
        timing.raster_size[0] = 0;
        assert_eq!(timing.frame_interval_ns(), None);
        timing.raster_size[0] = 2200;
        timing.pixel_clock_hz = 0;
        assert_eq!(timing.frame_interval_ns(), None);
        Ok(())
    }

    #[test]
    fn armed_head_stride_clock_and_lossless_replay() -> Result<(), NvError> {
        let raw = [
            0xFC00_0044, 0x800, 0x8123_4567, 0x0040_0000, 0x8101_1011,
            0x0040_0050, 0x05A0_0D70, 0x05A1_0D71, 0xA000_9000,
            0x8006_8030, 0x8007_8040, 0x85A7_8DB0, 0xFFFF_FFFA,
            0x0123_4567, 0xA, 0x0021_000E, 8, 2, 0x0031_0C08,
        ];
        let mut reads = Vec::new();
        let snapshot = HeadMirrorSnapshot::read(3, 2, |off| {
            reads.push(off);
            Ok(raw[reads.len() - 1])
        })?;
        assert_eq!(reads, [
            0x68B804, 0x68B808, 0x68B80C, 0x68B820, 0x68B830, 0x68B848, 0x68B84C,
            0x68B858, 0x68B864, 0x68B868, 0x68B86C, 0x68B870, 0x68B8C0,
            0x68B828, 0x68B8C4, 0x68BA18, 0x68BAD4, 0x68BAD8, 0x688340,
        ]);
        assert_eq!(snapshot.head(), 3);
        assert_eq!((snapshot.sor(), snapshot.sor_control), (2, raw[18]));
        assert_eq!(snapshot.timing(), HeadTiming {
            pixel_clock_hz: 0x5_0123_4567,
            adj1000div1001: true,
            hsync_negative: true,
            vsync_negative: false,
            raster_size: [0x9000, 0xA000],
            sync_end: [48, 6],
            blank_end: [64, 7],
            blank_start: [3504, 1447],
        });
        assert_eq!(writes(&snapshot.replay(5, 3440, Some(NOTIFY))?)?, [
            (0x260, 0x1234_5678), (0x264, 0x9ABC_DEFD), (0x20C, 0x1000),
            (0x3804, raw[0]), (0x3808, raw[1]), (0x380C, raw[2]), (0x3820, raw[3]),
            (0x3830, raw[4]), (0x3848, raw[5]), (0x384C, raw[6]), (0x3858, raw[7]),
            (0x3864, raw[8]), (0x3868, raw[9]), (0x386C, raw[10]), (0x3870, raw[11]),
            (0x38C0, raw[12]), (0x3828, raw[13]), (0x38C4, raw[14]), (0x3A18, raw[15]),
            (0x3AD4, raw[16]), (0x3AD8, raw[17]), (0x340, raw[18]),
            (0x1280, 3), (0x1284, 4), (0x1290, 0x0010_0D70),
            (0x218, 0), (0x21C, 1 << 5), (0x200, 0),
        ]);
        Ok(())
    }

    #[test]
    fn another_mode_changes_only_the_raster_the_clock_and_the_output() -> Result<(), NvError> {
        let firmware = HeadMirrorSnapshot::read(0, 0, |off| Ok(match off - nvca7d::ARMED_BASE {
            nvca7d::HEAD_SET_CONTROL_OUTPUT_RESOURCE => 0xFC00_0055,
            nvca7d::HEAD_SET_DISPLAY_ID => 0x100,
            nvca7d::HEAD_SET_VIEWPORT_SIZE_IN => 0x05A0_0D70,
            nvca7d::HEAD_SET_DSC_CONTROL => 1,
            nvca7d::SOR_SET_CONTROL => 0x101,
            _ => 0,
        }))?;
        let mode = DisplayMode {
            pixel_hz: 1_399_310_000, hactive: 3440, hfp: 8, hsync: 32, hbp: 120,
            vactive: 1440, vfp: 82, vsync: 8, vbp: 89, hsync_high: true, ..DisplayMode::default()
        };
        let head = firmware.with_mode(&mode, 1, SorProtocol::HdmiFrl)?;
        let mut pb = DispPushBuf::new();
        head.arm(&mut pb)?;
        assert_eq!(writes(&pb)?, [
            (0x2004, 0xFC00_0049), (0x2008, 0), (0x200C, 1_399_310_000), (0x2020, 0x100), (0x2030, 0),
            (0x2048, 0), (0x204C, 0x05A0_0D70), (0x2058, 0),
            (0x2064, 1619 << 16 | 3600), (0x2068, 7 << 16 | 31), (0x206C, 96 << 16 | 151), (0x2070, 1536 << 16 | 3591),
            (0x20C0, 0), (0x2028, 1_399_310_000), (0x20C4, 0), (0x2218, 82 << 16 | 97), (0x22D4, 0), (0x22D8, 0),
            (0x320, 0xC01),
        ]);
        assert_eq!(head.timing().frame_interval_ns(), Some(4_165_196));
        let off = head.detached();
        assert_eq!((off.sor(), off.sor_control, off.word(nvca7d::HEAD_SET_DISPLAY_ID)), (1, 0, 0));
        assert_eq!(off.timing(), head.timing());
        let fast = DisplayMode { pixel_hz: 0x1_8000_0001, ..mode };
        let head = firmware.with_mode(&fast, 0, SorProtocol::SingleTmdsA)?;
        assert_eq!([0x200C, 0x20C0, 0x2028, 0x20C4].map(|m| head.word(m)), [1, 3, 1, 3]);
        assert!(firmware.with_mode(&DisplayMode { interlaced: true, ..mode }, 0, SorProtocol::SingleTmdsA).is_err());
        assert!(firmware.with_mode(&DisplayMode { hsync: 0, ..mode }, 0, SorProtocol::SingleTmdsA).is_err());
        assert!(writes(&window_off()?)?.ends_with(&[(0x370, 1), (0x374, 0), (0x200, 0)]));
        Ok(())
    }

    #[test]
    fn a_mode_of_another_size_moves_the_viewport_and_the_fetch_bound() -> Result<(), NvError> {
        let firmware = HeadMirrorSnapshot::read(0, 0, |off| Ok(match off - nvca7d::ARMED_BASE {
            nvca7d::HEAD_SET_VIEWPORT_POINT_IN => 0x0001_0002,
            nvca7d::HEAD_SET_VIEWPORT_SIZE_IN => 0x05A0_0D70,
            _ => 0,
        }))?;
        assert_eq!(firmware.viewport(), (3440, 1440));
        let hd = DisplayMode {
            pixel_hz: 148_500_000, hactive: 1920, hfp: 88, hsync: 44, hbp: 148,
            vactive: 1080, vfp: 4, vsync: 5, vbp: 36, hsync_high: true, vsync_high: true, ..DisplayMode::default()
        };
        let head = firmware.with_mode(&hd, 0, SorProtocol::SingleTmdsA)?;
        let size = 1080 << 16 | 1920;
        assert_eq!([0x2048, 0x204C, 0x2058].map(|m| head.word(m)), [0, size, size]);
        assert_eq!(head.viewport(), (1920, 1080));
        assert_eq!(head.timing().display_mode(), hd);
        assert_eq!(ScanoutMode::of(&hd), ScanoutMode { width: 1920, height: 1080, refresh_mhz: 60_000, frame_period_ns: 16_666_667 });
        assert_eq!(Some(ScanoutMode::of(&hd).frame_period_ns), head.timing().frame_interval_ns());
        // The firmware's own size keeps its viewport words, whatever they were.
        let fast = DisplayMode { hactive: 3440, vactive: 1440, ..hd };
        assert_eq!([0x2048, 0x204C, 0x2058].map(|m| firmware.with_mode(&fast, 0, SorProtocol::SingleTmdsA).unwrap().word(m)), [0x0001_0002, 0x05A0_0D70, 0]);
        // A raster without a viewport word still has a size.
        let mut bare = head.detached();
        bare.set_word(nvca7d::HEAD_SET_VIEWPORT_SIZE_IN, 0);
        assert_eq!(bare.viewport(), (1920, 1080));
        let film = HeadTiming { adj1000div1001: true, ..head.timing() };
        assert_eq!(film.display_mode().pixel_hz, 148_351_648);

        let usage = 1 << 20 | 3440;
        assert_eq!(window_fetch_bound(usage, 1920), usage);
        assert_eq!(window_fetch_bound(usage | nvca7d::LAYOUT_PITCH, 1920), usage);
        assert_eq!(window_fetch_bound(usage | nvca7d::LAYOUT_BLOCKLINEAR, 1920), usage);
        assert_eq!(window_fetch_bound(usage, 3840), 1 << 20 | 3840);
        assert_eq!(window_fetch_bound(usage, 0x1_0000), 1 << 20 | 0x7FFF);
        Ok(())
    }

    #[test]
    fn connectors_are_named_by_kind_and_place() {
        let reply = |display_id: u32, count: u32, index: u32, kind: u32| {
            let mut p = Connector::request(display_id);
            for (at, word) in [(0x08, 1), (0x10, count), (0x14, index), (0x18, kind)] {
                p[at..at + 4].copy_from_slice(&u32::to_le_bytes(word));
            }
            p
        };
        assert_eq!(Connector::request(0x200)[..8], [0, 0, 0, 0, 0, 2, 0, 0]);
        let hdmi = Connector::parse(&reply(0x200, 1, 3, 0x61), 0x200);
        assert_eq!(hdmi, Some(Connector { index: 3, kind: 0x61 }));
        assert_eq!(Connector::parse(&reply(0x200, 1, 3, 0x61), 0x100), None);
        assert_eq!(Connector::parse(&reply(0x200, 0, 3, 0x61), 0x200), None);
        assert_eq!(Connector::parse(&reply(0x200, 1, 3, 0x61)[..71], 0x200), None);
        let dp = |index| Connector { index, kind: 0x46 };
        let all = [dp(0), dp(1), hdmi.unwrap(), dp(2), dp(1)];
        assert_eq!(Connector::name(hdmi, &all, false), "HDMI-A-1");
        assert_eq!(Connector::name(Some(dp(0)), &all, true), "DP-1");
        assert_eq!(Connector::name(Some(dp(2)), &all, true), "DP-3");
        // A connector RM does not describe is named after the firmware's link.
        assert_eq!(Connector::name(None, &all, false), "HDMI-A-1");
        assert_eq!(Connector::name(None, &[], true), "DP-1");
        assert_eq!(Connector::name(Some(Connector { index: 4, kind: 0x30 }), &all, true), "DP-1");
    }

    #[test]
    fn mirror_errors_stop_before_replay() -> Result<(), NvError> {
        assert!(HeadMirrorSnapshot::read(8, 0, |_| panic!("invalid head read")).is_err());
        assert!(HeadMirrorSnapshot::read(0, u32::MAX, |_| panic!("invalid SOR read")).is_err());
        let mut reads = 0;
        assert!(HeadMirrorSnapshot::read(0, 0, |_| {
            reads += 1;
            Err(NvError::NoDevice)
        }).is_err());
        assert_eq!(reads, 1);
        let snap = HeadMirrorSnapshot::read(0, 0, |off| Ok(if off == 0x68A004 { 8 } else { 0 }))?;
        assert!(snap.timing().vsync_negative && !snap.timing().hsync_negative);
        assert!(snap.replay(8, 1, None).is_err());
        assert!(snap.replay(0, 0, None).is_err());
        assert!(snap.replay(0, 0x8000, None).is_err());
        assert!(snap.replay(0, 3440, Some(DispAddress { address: 8, ..NOTIFY })).is_err());
        Ok(())
    }

    #[test]
    fn core_routing_and_distinct_cursor_interlocks() -> Result<(), NvError> {
        for i in 0..8 {
            assert_eq!(nvca7d::interlock_flags(true, 1 << i), 0x10000 | 1 << i);
            assert_eq!(nvca7e::interlock_flags(true, 1 << i), 1 | 2 << i);
        }
        let root = Nvca70AllocParams { num_heads: 4, num_sors: 3, num_dsis: 0 };
        let mut pb = DispPushBuf::new();
        pb.sor_control(&root, 2, 4, SorProtocol::HdmiFrl, true, 3)?
            .window_owner(7, Some(7))?.window_physical(7, 2)?.window_owner(7, None)?;
        assert_eq!(writes(&pb)?, [(0x340, 0x0031_0C04), (0x1380, 7), (0x1394, 2), (0x1380, 15)]);
        assert!(pb.sor_control(&root, 3, 4, SorProtocol::DpA, false, 0).is_err());
        assert!(pb.sor_control(&root, 0, 4, SorProtocol::DpA, false, 4).is_err());
        assert!(pb.window_owner(7, Some(8)).is_err());
        Ok(())
    }

    const FLIP: WindowFlip = WindowFlip {
        surface: DispAddress { address: 0, target: AddressTarget::PhysicalNvm },
        width: 3440,
        height: 1440,
        pitch: 16384,
        format: WindowFormat::X8R8G8B8,
        layout: SurfaceLayout::Pitch,
        notifier: Some(NOTIFY),
        release: Some((
            DispAddress { address: 0xAABB_CCDD_3344_5500, target: AddressTarget::PhysicalPci },
            0xFEDC_BA98_7654_3210,
        )),
        interlock_core: true,
    };

    #[test]
    fn gop_packed_bgrx_flip_includes_all_state_before_update() -> Result<(), NvError> {
        let size = 0x05A0_0D70;
        assert_eq!(writes(&FLIP.pushbuf()?)?, [
            (0x658, 0), (0x670, 5), (0x224, size), (0x228, 0), (0x22C, 0xE6), (0x230, 0x100),
            (0x290, 0), (0x298, size), (0x2A4, size), (0x2EC, 0x10000), (0x2F0, 0),
            (0x2F4, 1), (0x308, 1), (0x650, 0x1234_5678), (0x654, 0x9ABC_DEFD),
            (0x220, 0), (0x640, 0xAABB_CCDD), (0x644, 0x3344_5509), (0x648, 0), (0x64C, 0), (0x20C, 0xC800),
            (0x23C, 0xFEDC_BA98), (0x214, 0x7654_3210), (0x370, 1), (0x374, 0), (0x200, 0),
        ]);
        Ok(())
    }

    #[test]
    fn window_acquires_the_full_gr_sequence_and_awakens_on_release() -> Result<(), NvError> {
        let sem = DispAddress { address: 0x12_3456_7000, target: AddressTarget::PhysicalPciCoherent };
        let pairs = writes(&FLIP.pushbuf_after(Some((sem, 0x2345_6789_ABCD_EF01)))?)?;
        for entry in [(0x648, 0x12), (0x64C, 0x3456_700D), (0x30C, 0x2345_6789),
            (0x330, 0xA000), (0x334, 0xABCD_EF01), (0x20C, 0xE000)] {
            assert!(pairs.contains(&entry), "{entry:x?}");
        }
        assert_eq!(pairs.last(), Some(&(0x200, 0)));
        assert!(FLIP.pushbuf_after(Some((DispAddress { address: 1, ..sem }, 0))).is_err());
        Ok(())
    }

    #[test]
    fn native_flips_and_gop_restore_have_distinct_armed_kinds() -> Result<(), NvError> {
        for (height, log2) in [(32, 1), (2160, 4)] {
            let flip = WindowFlip {
                width: 3840, height, pitch: 15360,
                layout: SurfaceLayout::BlockLinear { gob_height_log2: log2 }, ..FLIP
            };
            assert_eq!(flip.iso_words()?, [0, 7]);
            let words = writes(&flip.pushbuf()?)?;
            assert!(words.contains(&(0x670, 7)));
            assert!(words.contains(&(0x228, u32::from(log2))));
            assert!(words.contains(&(0x230, 240)));
        }
        assert_eq!(FLIP.iso_words()?, [0, 5]);
        Ok(())
    }

    #[test]
    fn block_height_and_kind_are_independent_and_unused_bindings_are_disabled() -> Result<(), NvError> {
        for (format, code) in [
            (WindowFormat::A8R8G8B8, 0xCF), (WindowFormat::A8B8G8R8, 0xD5), (WindowFormat::X8B8G8R8, 0xF9),
        ] {
            let flip = WindowFlip {
                surface: DispAddress { address: 0xAABB_CCDD_EEFF_0010, target: AddressTarget::Iova },
                pitch: 0x1FFF * 64,
                layout: SurfaceLayout::BlockLinear { gob_height_log2: 5 },
                format, notifier: None, release: None, interlock_core: false, ..FLIP
            };
            let pairs = writes(&flip.pushbuf()?)?;
            for pair in [
                (0x658, 0xAABB_CCDD), (0x670, 0xEEFF_0013), (0x228, 5), (0x22C, code), (0x230, 0x1FFF),
                (0x654, 0), (0x644, 0), (0x370, 0),
            ] {
                assert!(pairs.contains(&pair));
            }
            assert!(!pairs.iter().any(|&(off, _)| matches!(off, 0x214 | 0x23C)));
        }
        Ok(())
    }

    #[test]
    fn invalid_flips_return_no_stream() {
        let bad = DispAddress { address: 8, ..NOTIFY };
        for flip in [
            WindowFlip { surface: bad, ..FLIP },
            WindowFlip { notifier: Some(bad), ..FLIP },
            WindowFlip { release: Some((bad, 1)), ..FLIP },
            WindowFlip { surface: DispAddress { address: u64::MAX - 15, ..NOTIFY }, ..FLIP },
            WindowFlip { width: 0, ..FLIP },
            WindowFlip { height: 0x1_0000, ..FLIP },
            WindowFlip { width: u32::MAX, ..FLIP },
            WindowFlip { pitch: 16385, ..FLIP },
            WindowFlip { pitch: 0x2000 * 64, ..FLIP },
            WindowFlip { pitch: 13760 - 64, ..FLIP },
            WindowFlip { layout: SurfaceLayout::BlockLinear { gob_height_log2: 6 }, ..FLIP },
        ] {
            assert!(flip.pushbuf().is_err(), "{flip:?}");
        }
    }

    #[test]
    fn notifier_status_is_independent_of_timestamp_and_reserved_fields() -> Result<(), NvError> {
        let mut p = [0xFF; 16];
        DispNotifier::arm_not_begun(&mut p);
        assert_eq!(p, [0; 16]);
        assert_eq!(DispNotifier::parse(&p)?, DispNotifier {
            present_count: 0, field: false, flip_type: FlipType::NonTearing,
            status: NotifierStatus::NotBegun, timestamp: 0,
        });
        p[..4].copy_from_slice(&0x7FFF_FFA5u32.to_le_bytes());
        p[4..8].fill(0xFF);
        p[8..].copy_from_slice(&0xFEDC_BA98_0123_4567u64.to_le_bytes());
        assert_eq!(DispNotifier::parse(&p)?, DispNotifier {
            present_count: 0xA5, field: true, flip_type: FlipType::Immediate,
            status: NotifierStatus::Begun, timestamp: 0xFEDC_BA98_0123_4567,
        });
        p[3] = 0x80;
        assert_eq!(DispNotifier::parse(&p)?.status, NotifierStatus::Finished);
        p[3] = 0xC0;
        assert!(DispNotifier::parse(&p).is_err());
        assert!(DispNotifier::parse(&p[..15]).is_err());
        assert!(DispNotifier::parse(&[0; 17]).is_err());
        Ok(())
    }

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn static_info_observes_byte_flags_and_c_padding() -> Result<(), NvError> {
        assert_eq!(GET_STATIC_INFO, 0x20800A01);
        let mut p = bytes(&[0xAABBCCDD, 0xAA, 0xFFFFFF01, 4, 9, 0x1234, 0x5678, 0xFFFF0100, 17]);
        assert_eq!(DispStaticInfo::parse(&p)?, DispStaticInfo {
            fe_hw_sys_cap: 0xAABBCCDD, window_present_mask: 0xAA, fb_remapper_enabled: true,
            num_heads: 4, i2c_port: 9, internal_disp_active_mask: 0x1234,
            embedded_display_port_mask: 0x5678, external_mux_supported: false,
            internal_mux_supported: true, num_disp_channels: 17,
        });
        assert!(DispStaticInfo::parse(&p[..35]).is_err());
        assert!(DispStaticInfo::parse(&[0; 37]).is_err());
        p[29] = 2;
        assert!(DispStaticInfo::parse(&p).is_err());
        Ok(())
    }

    #[test]
    fn instance_memory_uses_64_bit_fields_and_checks_extent() -> Result<(), NvError> {
        assert_eq!(WRITE_INST_MEM, 0x20800A49);
        let params = DispInstMemParams {
            phys_addr: 0x1122_3344_5566_7788,
            size: 0x0000_0001_0000_1000,
            addr_space: AddrSpace::Sysmem,
            cpu_cache_attr: CpuCacheAttr::WriteCombined,
        };
        assert_eq!(&params.encode()?[..], bytes(&[0x55667788, 0x11223344, 0x1000, 1, 1, 2]));
        let vram = DispInstMemParams { phys_addr: 0xA0000, size: 0x10000, addr_space: AddrSpace::Fbmem, ..params };
        assert_eq!(&vram.encode()?[..], bytes(&[0xA0000, 0, 0x10000, 0, 2, 2]));
        assert!(DispInstMemParams { phys_addr: 0xA1000, ..vram }.encode().is_err());
        for (phys_addr, size) in [(0, 0), (4, 8), (8, 4), (u64::MAX - 7, 16)] {
            assert!(DispInstMemParams { phys_addr, size, ..params }.encode().is_err());
        }
        Ok(())
    }

    #[test]
    fn display_common_discovery_checks_lengths_and_echoes() -> Result<(), NvError> {
        assert_eq!(NV04_DISPLAY_COMMON, 0x73);
        for (query, id, request, response, reply) in [
            (DispQuery::NumHeads { flags: 1 }, 0x730102, bytes(&[3, 1, 0]), bytes(&[3, 1, 4]),
                DispReply::NumHeads(4)),
            (DispQuery::Supported, 0x730107, bytes(&[3, 0, 0]), bytes(&[3, 0x400020, 0x20]),
                DispReply::Supported { display_mask: 0x400020, display_mask_ddc: 0x20 }),
            (DispQuery::ConnectState { flags: 0x72, display_mask: 0x400020 }, 0x730108,
                bytes(&[3, 0x72, 0x400020, 0]), bytes(&[3, 0x72, 0x400000, 250]),
                DispReply::ConnectState { display_mask: 0x400000, retry_time_ms: 250 }),
            (DispQuery::Active { head: 2, flags: 1 }, 0x73010C,
                bytes(&[3, 2, 1, 0]), bytes(&[3, 2, 1, 0x400000]),
                DispReply::Active { display_id: 0x400000 }),
        ] {
            assert_eq!(query.request(3)?, (id, request));
            assert_eq!(query.parse_reply(3, &response)?, reply);
            assert!(query.parse_reply(2, &response).is_err());
            assert!(query.parse_reply(3, &response[..response.len() - 1]).is_err());
            assert!(query.parse_reply(3, &[0; 17]).is_err());
        }
        assert!(DispQuery::NumHeads { flags: 2 }.request(0).is_err());
        assert!(DispQuery::NumHeads { flags: 0 }.parse_reply(3, &bytes(&[3, 1, 4])).is_err());
        for flags in [3, 4, 0x80] {
            assert!(DispQuery::ConnectState { flags, display_mask: 1 }.request(0).is_err());
        }
        let connect = DispQuery::ConnectState { flags: 1, display_mask: 1 };
        assert!(connect.parse_reply(3, &bytes(&[3, 0, 1, 250])).is_err());
        assert!(DispQuery::Active { head: 8, flags: 0 }.request(0).is_err());
        let active = DispQuery::Active { head: 1, flags: 0 };
        assert!(active.parse_reply(3, &bytes(&[3, 0, 0, 1])).is_err());
        assert!(active.parse_reply(3, &bytes(&[3, 1, 2, 1])).is_err());
        Ok(())
    }

    #[test]
    fn root_and_channel_allocations_keep_host_pointers_off_wire() -> Result<(), NvError> {
        assert_eq!(NVCA70_DISPLAY, 0xCA70);
        assert_eq!(Nvca70AllocParams::REQUEST, [0; 12]);
        assert_eq!(Nvca70AllocParams::parse(&bytes(&[4, 3, 2]))?,
            Nvca70AllocParams { num_heads: 4, num_sors: 3, num_dsis: 2 });
        assert!(Nvca70AllocParams::parse(&[0; 11]).is_err());
        assert!(Nvca70AllocParams::parse(&[0; 16]).is_err());
        let mut params = DispChannelDmaAllocParams {
            channel: DispChannel::Core,
            h_object_buffer: 0x1234_5678, h_object_notify: 42, offset: 0xFFFC,
            flags: 0xDDEE_FF00, pb_size: ChannelPbSize::KiB64,
        };
        for (channel, class, instance) in [
            (DispChannel::Core, 0xCA7D, 0),
            (DispChannel::Window(7), 0xCA7E, 7),
            (DispChannel::WindowImmediate(3), 0xCA7B, 3),
        ] {
            params.channel = channel;
            assert_eq!(channel.class(), class);
            assert_eq!(&params.encode()?[..], bytes(&[instance, 0x12345678, 42, 0xFFFC, 0, 0, 0xDDEEFF00, 4, 1, 0]));
        }
        params.channel = DispChannel::CursorImmediate(0);
        assert!(params.encode().is_err());
        params.channel = DispChannel::Window(8);
        assert!(params.encode().is_err());
        params.channel = DispChannel::Core;
        params.pb_size = ChannelPbSize::KiB4;
        assert!(params.encode().is_err());
        params.offset = 2;
        assert!(params.encode().is_err());
        Ok(())
    }

    #[test]
    fn channel_pushbuffer_uses_physical_targets_and_byte_valid() -> Result<(), NvError> {
        assert_eq!(CHANNEL_PUSHBUFFER, 0x20800A58);
        let binding = DispChannelPushbuffer {
            channel: DispChannel::Window(7), physical_addr: 0x1122_3344_5566_7000,
            limit: 0xFFFF, address_space: AddrSpace::Sysmem, cache_snoop: true,
            target: PBTargetAperture::PhysPciCoherent, pb_size: ChannelPbSize::KiB64,
        };
        let mut p = binding.encode()?;
        assert_eq!(&p[..], bytes(&[
            1, 0, 0x55667000, 0x11223344, 0xFFFF, 0, 1, 0xCA7E, 7, 1, 3, 4, 1, 0,
        ]));
        p[4..8].fill(0xFF);
        p[37..40].fill(0xFF);
        p[52..56].fill(0xFF);
        assert_eq!(DispChannelPushbuffer::parse(&p)?, binding);
        for (off, bad) in [(0, 0), (8, 1), (16, 0), (25, 1), (28, 0), (32, 8), (36, 0),
            (36, 2), (40, 4), (40, 1), (44, 5), (48, 0)]
        {
            let mut invalid = p;
            invalid[off] = bad;
            assert!(DispChannelPushbuffer::parse(&invalid).is_err(), "offset {off}");
        }
        assert!(DispChannelPushbuffer::parse(&p[..55]).is_err());
        assert!(DispChannelPushbuffer::parse(&[0; 57]).is_err());
        for (channel, address_space, target, class, index, aperture) in [
            (DispChannel::Core, AddrSpace::Fbmem, PBTargetAperture::PhysNvm, 0xCA7D, 0, 1),
            (DispChannel::WindowImmediate(3), AddrSpace::Sysmem, PBTargetAperture::PhysPci, 0xCA7B, 3, 2),
        ] {
            let pb = DispChannelPushbuffer { channel, address_space, target, cache_snoop: false, ..binding };
            let p = pb.encode()?;
            assert_eq!(&p[24..44], bytes(&[0, class, index, 1, aperture]));
            assert_eq!(DispChannelPushbuffer::parse(&p)?, pb);
        }
        let pio = DispChannelPushbuffer {
            channel: DispChannel::CursorImmediate(4), address_space: AddrSpace::Fbmem, physical_addr: 0,
            limit: 0, cache_snoop: false, target: PBTargetAperture::Iova, pb_size: ChannelPbSize::KiB4,
        };
        assert_eq!(&pio.encode()?[..], bytes(&[2, 0, 0, 0, 0, 0, 0, 0xCA7A, 4, 0, 0, 0, 1, 0]));
        assert_eq!(DispChannelPushbuffer::parse(&pio.encode()?)?, pio);
        assert!(DispChannelPushbuffer { physical_addr: 0x1000, ..pio }.encode().is_err());
        assert!(DispChannelPushbuffer { physical_addr: u64::MAX - 4095, ..binding }.encode().is_err());
        assert!(DispChannelPushbuffer { address_space: AddrSpace::Fbmem, ..binding }.encode().is_err());
        Ok(())
    }

    #[test]
    fn userd_apertures_distinguish_dma_and_pio() -> Result<(), NvError> {
        use DispChannel::*;
        assert_eq!(Core.userd_size(), 0x10000);
        assert_eq!(Core.dma_registers()?, (0x680000, 0x680004));
        for w in 0..32 {
            let offset = w * 0x1000;
            assert_eq!(Window(w).userd_size(), 0x1000);
            assert_eq!(Window(w).dma_registers()?, (0x690000 + offset, 0x690004 + offset));
            assert_eq!(WindowImmediate(w).dma_registers()?, (0x6B0000 + offset, 0x6B0004 + offset));
        }
        assert_eq!(CursorImmediate(7).userd_base()?, 0x6DF000);
        assert!(CursorImmediate(0).dma_registers().is_err());
        for channel in [Window(32), WindowImmediate(u32::MAX), CursorImmediate(8)] {
            assert!(channel.userd_base().is_err());
        }
        Ok(())
    }

    #[test]
    fn ring_pointers_count_dwords_for_each_allocation_size() -> Result<(), NvError> {
        use ChannelPbSize::*;
        assert_eq!((PUT, GET), (0, 4));
        for (i, size) in [KiB4, KiB8, KiB16, KiB32, KiB64].into_iter().enumerate() {
            assert_eq!(size as usize, i);
            let limit = 4096 << i;
            assert_eq!(size.bytes(), limit);
            assert_eq!(size.dword_index(limit - 4)?, limit / 4 - 1);
            assert_eq!(size.byte_offset(limit / 4 - 1)?, limit - 4);
            assert!(size.dword_index(limit).is_err());
            assert!(size.dword_index(1).is_err());
            assert!(size.byte_offset(limit / 4).is_err());
            assert!(size.byte_offset(u32::MAX).is_err());
        }
        assert_eq!(KiB64.dword_index(0xFFFC)?, 0x3FFF);
        Ok(())
    }
}
