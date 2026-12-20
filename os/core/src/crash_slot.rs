//! The non-volatile crash slot: what a fatal path leaves on the boot disk for the next boot.
//!
//! The store keeps one extent (`store::STORE_EXTENT_ID_CRASH_SLOT`, 256 KiB) holding two
//! 128 KiB slots, A in its first 32 blocks and B in the next 32. Crash sequence `S` lives in
//! slot `S & 1`, and a boot always writes the sequence after the highest it found, so the
//! newest whole image is never the one being written: a torn write leaves the other slot as it
//! was, and the image it tore fails its CRC.
//!
//! A slot image, every field explicit little-endian at a fixed offset (nothing is cast):
//!
//! ```text
//!   0      FlightHeader    generation = crash sequence; boot id, epoch, reset cause, and the
//!                          rings section's shape (sources x ring_slots)
//!   64     directory       magic, schema, arch, reason, core, section lengths, image CRC32
//!   128    FatalRecord     flight_format's first-fatal record, zeros when there was none
//!   768    detail          registers and up to 16 return addresses of a frame-pointer walk
//!   1280   rings           `sources` FlightRing images, each rounded up to 64 bytes
//!   ...    console         the newest UTF-8 console text that fits, oldest byte first
//! ```
//!
//! Encoding writes into a caller's buffer and allocates nothing, so the fatal path can build an
//! image with interrupts masked and the heap in any state. Decoding borrows the bytes read back.
#![forbid(unsafe_code)]

use crate::abi::Crc32;
use crate::flight_format::{FatalCause, FatalRecord, FlightHeader, FormatError, RegionLayout, ResetCause, RingImage, FATAL_RECORD_LEN, HEADER_LEN};
use core::fmt::{self, Write};

pub const SLOT_MAGIC: [u8; 8] = *b"MKPCRS01";
pub const SLOT_SCHEMA: u16 = 1;
/// Bytes of one slot.
pub const CRASH_SLOT_LEN: usize = 128 * 1024;
/// 4 KiB blocks of one slot.
pub const CRASH_SLOT_BLOCKS: u64 = (CRASH_SLOT_LEN / BLOCK) as u64;
/// Blocks of the store extent that holds slots A and B.
pub const CRASH_EXTENT_BLOCKS: u64 = 2 * CRASH_SLOT_BLOCKS;
pub const CRASH_EXTENT_BYTES: u64 = CRASH_EXTENT_BLOCKS * BLOCK as u64;
/// Return addresses a slot keeps.
pub const MAX_FRAMES: usize = 16;
/// General registers a slot keeps: x0..x30 on AArch64, the 15 integer registers on x86-64.
pub const MAX_GPRS: usize = 32;
/// Reports `/var/crash` keeps before the oldest is dropped.
pub const MAX_KEPT_REPORTS: usize = 16;

const BLOCK: usize = 4096;
const DIR_AT: usize = HEADER_LEN;
const DIR_LEN: usize = 64;
const DIR_CRC_AT: usize = DIR_AT + 60;
const FATAL_AT: usize = DIR_AT + DIR_LEN;
const DETAIL_AT: usize = (FATAL_AT + FATAL_RECORD_LEN).next_multiple_of(64);
const DETAIL_LEN: usize = 512;
const RINGS_AT: usize = DETAIL_AT + DETAIL_LEN;
const FLAG_FATAL_RECORD: u16 = 1;

const _: () = assert!(DETAIL_AT == 768 && RINGS_AT == 1280 && CRASH_SLOT_LEN % BLOCK == 0);

fn rd16(b: &[u8], at: usize) -> u16 { u16::from_le_bytes([b[at], b[at + 1]]) }
fn rd32(b: &[u8], at: usize) -> u32 { u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]) }
fn rd64(b: &[u8], at: usize) -> u64 { u64::from(rd32(b, at)) | u64::from(rd32(b, at + 4)) << 32 }
fn wr16(b: &mut [u8], at: usize, v: u16) { b[at..at + 2].copy_from_slice(&v.to_le_bytes()) }
fn wr32(b: &mut [u8], at: usize, v: u32) { b[at..at + 4].copy_from_slice(&v.to_le_bytes()) }
fn wr64(b: &mut [u8], at: usize, v: u64) { b[at..at + 8].copy_from_slice(&v.to_le_bytes()) }

/// The architecture whose registers a slot holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashArch {
    X86_64,
    Aarch64,
    Other(u8),
}

impl CrashArch {
    pub const fn code(self) -> u8 {
        match self { Self::X86_64 => 1, Self::Aarch64 => 2, Self::Other(c) => c }
    }
    pub const fn from_code(c: u8) -> Self {
        match c { 1 => Self::X86_64, 2 => Self::Aarch64, c => Self::Other(c) }
    }
    pub const fn name(self) -> &'static str {
        match self { Self::X86_64 => "x86_64", Self::Aarch64 => "aarch64", Self::Other(_) => "unknown" }
    }
    /// The name of general register `i` in a slot of this architecture.
    pub fn gpr_name(self, i: usize) -> GprName {
        GprName(self, i)
    }
}

/// Register names for the text report.
pub struct GprName(CrashArch, usize);

impl fmt::Display for GprName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const X86: [&str; 15] = ["rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15"];
        match (self.0, self.1) {
            (CrashArch::X86_64, i) if i < X86.len() => f.write_str(X86[i]),
            (CrashArch::Aarch64, i) => write!(f, "x{i}"),
            (_, i) => write!(f, "r{i}"),
        }
    }
}

/// Why the machine stopped, in the terms of the path that caught it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashReason {
    Panic,
    /// A synchronous exception: a data or instruction abort, an undefined instruction, a page
    /// fault, a general protection fault.
    SyncFault,
    /// An exception the interrupt path took: an SError, an unexpected vector.
    IrqFault,
    /// A watchdog bit before it reset the machine: a hang, a stalled worker.
    Watchdog,
    /// A fast-interrupt storm nothing could acknowledge.
    FiqStorm,
    MachineCheck,
    /// A real-time core stopped itself.
    SafeStop,
    /// A trial boot that missed its supervisor's deadline.
    TrialRollback,
    Other(u8),
}

impl CrashReason {
    pub const fn code(self) -> u8 {
        match self {
            Self::Panic => 1, Self::SyncFault => 2, Self::IrqFault => 3, Self::Watchdog => 4, Self::FiqStorm => 5,
            Self::MachineCheck => 6, Self::SafeStop => 7, Self::TrialRollback => 8, Self::Other(c) => c,
        }
    }
    pub const fn from_code(c: u8) -> Self {
        match c {
            1 => Self::Panic, 2 => Self::SyncFault, 3 => Self::IrqFault, 4 => Self::Watchdog, 5 => Self::FiqStorm,
            6 => Self::MachineCheck, 7 => Self::SafeStop, 8 => Self::TrialRollback, c => Self::Other(c),
        }
    }
    /// The reason a flight-record cause names, for paths that only know the cause.
    pub const fn from_cause(cause: FatalCause) -> Self {
        match cause {
            FatalCause::Panic => Self::Panic,
            FatalCause::CpuException => Self::SyncFault,
            FatalCause::MachineCheck => Self::MachineCheck,
            FatalCause::WatchdogExpiry | FatalCause::WorkerStall | FatalCause::LockStall => Self::Watchdog,
            FatalCause::BootTrialFailed => Self::TrialRollback,
            _ => Self::Panic,
        }
    }
    /// The reset cause the next boot records for a crash of this reason.
    pub const fn reset_cause(self) -> ResetCause {
        match self {
            Self::Watchdog => ResetCause::SupervisorWatchdog,
            Self::TrialRollback => ResetCause::TrialRollback,
            _ => ResetCause::Panic,
        }
    }
}

/// The failing CPU's state as the fatal path saw it. A field the path could not observe stays
/// `None`; registers count only up to `gpr_count`, frames up to `frame_count`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrashDetail {
    pub arch: CrashArch,
    pub reason: CrashReason,
    pub core: u32,
    pub uptime_ns: u64,
    pub pc: Option<u64>,
    pub sp: Option<u64>,
    /// The link register on AArch64; unused on x86-64, where the return address is on the stack.
    pub lr: Option<u64>,
    pub fp: Option<u64>,
    /// FAR_EL1 or CR2.
    pub fault_addr: Option<u64>,
    /// ESR_EL1 or the exception's error code.
    pub syndrome: Option<u64>,
    /// SPSR/PSTATE or RFLAGS.
    pub flags: Option<u64>,
    /// The exception vector (x86-64) or the exception class's vector slot (AArch64).
    pub vector: Option<u64>,
    pub gpr_count: u8,
    pub gprs: [u64; MAX_GPRS],
    pub frame_count: u8,
    pub frames: [u64; MAX_FRAMES],
    /// The first frame a stack scan found (`scan_stack`): it and the frames after it are
    /// return-address candidates, not a verified chain. `None` when no scan added any.
    pub scanned_from: Option<u8>,
}

impl CrashDetail {
    pub const fn new(arch: CrashArch, reason: CrashReason, core: u32, uptime_ns: u64) -> Self {
        Self {
            arch, reason, core, uptime_ns, pc: None, sp: None, lr: None, fp: None, fault_addr: None, syndrome: None,
            flags: None, vector: None, gpr_count: 0, gprs: [0; MAX_GPRS], frame_count: 0, frames: [0; MAX_FRAMES],
            scanned_from: None,
        }
    }

    /// Keeps the first `MAX_GPRS` of `regs`, in the architecture's order.
    pub fn set_gprs(&mut self, regs: &[u64]) {
        let n = regs.len().min(MAX_GPRS);
        self.gprs[..n].copy_from_slice(&regs[..n]);
        self.gpr_count = n as u8;
    }

    pub fn gprs(&self) -> &[u64] { &self.gprs[..usize::from(self.gpr_count).min(MAX_GPRS)] }
    pub fn frames(&self) -> &[u64] { &self.frames[..usize::from(self.frame_count).min(MAX_FRAMES)] }

    /// Appends a return address; `false` once the slot's frames are full.
    pub fn push_frame(&mut self, pc: u64) -> bool {
        let n = usize::from(self.frame_count);
        if n >= MAX_FRAMES {
            return false;
        }
        self.frames[n] = pc;
        self.frame_count += 1;
        true
    }

    /// Takes the CPU fields a flight record carries where this detail has none.
    pub fn fill_from_record(&mut self, r: &FatalRecord) {
        self.pc = self.pc.or(r.cpu_state.ip);
        self.sp = self.sp.or(r.cpu_state.sp);
        self.fp = self.fp.or(r.cpu_state.fp);
        self.fault_addr = self.fault_addr.or(r.mm.fault_va);
    }

    /// Walks a frame-pointer chain from `fp`: both architectures keep `[previous fp, return
    /// address]` at the frame pointer. `read` returns the word at an address, or `None` where it
    /// may not be read; the walk also stops at a frame outside `stack` or not above the last one,
    /// so a corrupt chain ends the walk instead of looping. Returns the frames added.
    pub fn walk_frame_pointers(&mut self, mut fp: u64, stack: core::ops::Range<u64>, mut read: impl FnMut(u64) -> Option<u64>) -> usize {
        let before = self.frame_count;
        while usize::from(self.frame_count) < MAX_FRAMES {
            if fp % 8 != 0 || fp < stack.start || fp.checked_add(16).is_none_or(|end| end > stack.end) {
                break;
            }
            let (Some(next), Some(ret)) = (read(fp), read(fp + 8)) else { break };
            if ret == 0 {
                break;
            }
            self.push_frame(ret);
            if next <= fp {
                break;
            }
            fp = next;
        }
        usize::from(self.frame_count - before)
    }

    /// For code built without frame pointers: every word of `stack`, from its start and at most
    /// `max_words` of them, that points into `text`, as a return-address candidate. Some are
    /// stale values left on the stack, so the report labels them (`scanned_from`). `read`
    /// returns the word at an address, or `None` where it may not be read. Returns the frames
    /// added.
    pub fn scan_stack(&mut self, stack: core::ops::Range<u64>, text: core::ops::Range<u64>, max_words: usize,
        mut read: impl FnMut(u64) -> Option<u64>) -> usize {
        let before = self.frame_count;
        let mut at = stack.start.next_multiple_of(8);
        for _ in 0..max_words {
            if usize::from(self.frame_count) >= MAX_FRAMES || at.checked_add(8).is_none_or(|end| end > stack.end) {
                break;
            }
            let Some(word) = read(at) else { break };
            if text.contains(&word) && self.frames().last() != Some(&word) {
                self.push_frame(word);
            }
            at += 8;
        }
        if self.frame_count > before && self.scanned_from.is_none() {
            self.scanned_from = Some(before);
        }
        usize::from(self.frame_count - before)
    }

    fn encode(&self, b: &mut [u8]) {
        let b = &mut b[..DETAIL_LEN];
        b.fill(0);
        let mut valid = 0u64;
        for (i, v) in [self.pc, self.sp, self.lr, self.fp, self.fault_addr, self.syndrome, self.flags, self.vector].into_iter().enumerate() {
            if let Some(v) = v {
                valid |= 1 << i;
                wr64(b, 8 + i * 8, v);
            }
        }
        wr64(b, 0, valid);
        wr64(b, 72, self.uptime_ns);
        b[80] = self.gpr_count.min(MAX_GPRS as u8);
        b[81] = self.frame_count.min(MAX_FRAMES as u8);
        b[82] = self.scanned_from.unwrap_or(u8::MAX);
        for (i, r) in self.gprs.iter().enumerate() {
            wr64(b, 88 + i * 8, *r);
        }
        for (i, f) in self.frames.iter().enumerate() {
            wr64(b, 88 + MAX_GPRS * 8 + i * 8, *f);
        }
    }

    fn decode(arch: CrashArch, reason: CrashReason, core: u32, b: &[u8]) -> Result<Self, FormatError> {
        let valid = rd64(b, 0);
        if valid >> 8 != 0 {
            return Err(FormatError::Invalid("detail validity bits"));
        }
        let word = |i: usize| (valid >> i & 1 != 0).then(|| rd64(b, 8 + i * 8));
        let mut d = Self::new(arch, reason, core, rd64(b, 72));
        (d.pc, d.sp, d.lr, d.fp, d.fault_addr, d.syndrome, d.flags, d.vector) =
            (word(0), word(1), word(2), word(3), word(4), word(5), word(6), word(7));
        if usize::from(b[80]) > MAX_GPRS || usize::from(b[81]) > MAX_FRAMES {
            return Err(FormatError::Invalid("detail counts"));
        }
        d.gpr_count = b[80];
        d.frame_count = b[81];
        d.scanned_from = (b[82] != u8::MAX).then_some(b[82]);
        for i in 0..MAX_GPRS {
            d.gprs[i] = rd64(b, 88 + i * 8);
        }
        for i in 0..MAX_FRAMES {
            d.frames[i] = rd64(b, 88 + MAX_GPRS * 8 + i * 8);
        }
        Ok(d)
    }
}

const _: () = assert!(88 + (MAX_GPRS + MAX_FRAMES) * 8 <= DETAIL_LEN);

/// Which half of the extent a sequence uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotCopy {
    A,
    B,
}

impl SlotCopy {
    pub const fn for_seq(seq: u64) -> Self {
        if seq & 1 == 0 { Self::A } else { Self::B }
    }
    /// The slot's first block inside the extent.
    pub const fn block_offset(self) -> u64 {
        match self { Self::A => 0, Self::B => CRASH_SLOT_BLOCKS }
    }
    /// The slot's bytes inside an image of the whole extent.
    pub const fn byte_range(self) -> core::ops::Range<usize> {
        let at = self.block_offset() as usize * BLOCK;
        at..at + CRASH_SLOT_LEN
    }
}

/// Builds one slot image in place. Every step only copies into the buffer it was given.
pub struct SlotBuilder<'a> {
    buf: &'a mut [u8],
    header: FlightHeader,
    detail: CrashDetail,
    fatal: bool,
    ring_len: usize,
    rings: u32,
    console_at: usize,
    console_len: usize,
    console_dropped: u64,
}

impl<'a> SlotBuilder<'a> {
    /// Starts an image of crash `seq` in `buf` (at least `CRASH_SLOT_LEN` bytes). `None` when
    /// the buffer is too small.
    pub fn new(buf: &'a mut [u8], seq: u64, boot_id: u64, exec_generation: u64, detail: &CrashDetail, fatal: Option<&FatalRecord>) -> Option<Self> {
        let buf = buf.get_mut(..CRASH_SLOT_LEN)?;
        buf[..RINGS_AT].fill(0);
        if let Some(r) = fatal {
            buf[FATAL_AT..FATAL_AT + FATAL_RECORD_LEN].copy_from_slice(&r.encode());
        }
        let mut detail = *detail;
        if let Some(r) = fatal {
            detail.fill_from_record(r);
        }
        detail.encode(&mut buf[DETAIL_AT..]);
        let header = FlightHeader {
            generation: seq, boot_id, exec_generation, reset_cause: detail.reason.reset_cause(),
            lost_optional_events: 0, sources: 0, ring_slots: 0,
        };
        Some(Self { buf, header, detail, fatal: fatal.is_some(), ring_len: 0, rings: 0, console_at: RINGS_AT, console_len: 0, console_dropped: 0 })
    }

    /// Appends one ring image of `ring_slots` slots, as `FlightRing::write_image` writes it.
    /// Every ring of a slot has the same shape. `false` when it does not fit or `write` fails;
    /// nothing is kept then.
    pub fn push_ring(&mut self, ring_slots: u32, write: impl FnOnce(&mut [u8]) -> Option<usize>) -> bool {
        let layout = RegionLayout { sources: 1, ring_slots };
        let len = layout.ring(0).map_or(0, |r| r.len());
        if len == 0 || self.console_len != 0 || (self.rings != 0 && self.header.ring_slots != ring_slots) {
            return false;
        }
        let stride = layout.ring_stride();
        let at = self.console_at;
        let Some(area) = self.buf.get_mut(at..at + stride) else { return false };
        area.fill(0);
        if write(&mut area[..len]) != Some(len) {
            area.fill(0);
            return false;
        }
        self.header.ring_slots = ring_slots;
        self.ring_len = len;
        self.rings += 1;
        self.header.sources = self.rings;
        self.console_at += stride;
        true
    }

    /// Room left for console text.
    pub fn console_room(&self) -> usize {
        CRASH_SLOT_LEN - self.console_at - self.console_len
    }

    /// Keeps the newest console text that fits: `older` then `newer`, as a ring hands out its
    /// two halves. Text that does not fit is dropped from the oldest end and counted.
    pub fn push_console(&mut self, older: &[u8], newer: &[u8]) {
        let room = self.console_room();
        let total = older.len() + newer.len();
        let keep = total.min(room);
        let mut skip = total - keep;
        self.console_dropped += skip as u64;
        let mut at = self.console_at + self.console_len;
        for part in [older, newer] {
            let s = skip.min(part.len());
            skip -= s;
            let part = &part[s..];
            self.buf[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        self.console_len += keep;
    }

    /// Seals the image: the header, the directory and the CRC. Returns the bytes to write, a
    /// whole number of 4 KiB blocks.
    pub fn finish(self) -> usize {
        let total = self.console_at + self.console_len;
        let blocks_len = total.next_multiple_of(BLOCK);
        self.buf[total..blocks_len].fill(0);
        self.buf[..HEADER_LEN].copy_from_slice(&self.header.encode());
        let d = &mut self.buf[DIR_AT..DIR_AT + DIR_LEN];
        d.fill(0);
        d[..8].copy_from_slice(&SLOT_MAGIC);
        wr16(d, 8, SLOT_SCHEMA);
        wr16(d, 10, DIR_LEN as u16);
        d[12] = self.detail.arch.code();
        d[13] = self.detail.reason.code();
        wr16(d, 14, if self.fatal { FLAG_FATAL_RECORD } else { 0 });
        wr32(d, 16, self.detail.core);
        wr32(d, 20, self.ring_len as u32);
        wr32(d, 24, self.console_len as u32);
        wr32(d, 28, total as u32);
        wr64(d, 32, self.console_dropped);
        let crc = image_crc(self.buf, total);
        wr32(self.buf, DIR_CRC_AT, crc);
        blocks_len
    }
}

/// CRC32 of an image's first `total` bytes, with its own CRC field taken as zero.
fn image_crc(b: &[u8], total: usize) -> u32 {
    let mut crc = Crc32::new();
    crc.update(&b[..DIR_CRC_AT]);
    crc.update(&[0; 4]);
    crc.update(&b[DIR_CRC_AT + 4..total]);
    crc.finish()
}

/// A slot image read back whole.
#[derive(Clone, Copy, Debug)]
pub struct CrashSlot<'a> {
    pub header: FlightHeader,
    pub detail: CrashDetail,
    pub fatal: Option<FatalRecord>,
    /// Console bytes the fatal path had and could not keep.
    pub console_dropped: u64,
    pub console: &'a [u8],
    rings: &'a [u8],
    ring_len: usize,
    /// The image's bytes, as written.
    pub image: &'a [u8],
}

impl<'a> CrashSlot<'a> {
    /// The crash's sequence number: the header's generation.
    pub fn seq(&self) -> u64 { self.header.generation }

    /// The rings, in the order the fatal path pushed them.
    pub fn rings(&self) -> impl Iterator<Item = Result<RingImage<'a>, FormatError>> + 'a {
        let (rings, len, n) = (self.rings, self.ring_len, self.header.sources as usize);
        let stride = RegionLayout { sources: 1, ring_slots: self.header.ring_slots }.ring_stride();
        (0..n).map(move |i| RingImage::parse(&rings[i * stride..i * stride + len]))
    }
}

/// Reads one slot image. Every image the builder sealed reads back; anything else is an error.
pub fn decode_slot(b: &[u8]) -> Result<CrashSlot<'_>, FormatError> {
    if b.len() < RINGS_AT {
        return Err(FormatError::Short);
    }
    let d = &b[DIR_AT..DIR_AT + DIR_LEN];
    if d[..8] != SLOT_MAGIC {
        return Err(FormatError::Magic);
    }
    match rd16(d, 8) {
        SLOT_SCHEMA if usize::from(rd16(d, 10)) == DIR_LEN => {}
        SLOT_SCHEMA => return Err(FormatError::Invalid("directory length")),
        schema => return Err(FormatError::UnsupportedSchema(schema)),
    }
    let total = rd32(d, 28) as usize;
    let (ring_len, console_len) = (rd32(d, 20) as usize, rd32(d, 24) as usize);
    if total < RINGS_AT || total > CRASH_SLOT_LEN {
        return Err(FormatError::Invalid("image length"));
    }
    if total > b.len() {
        return Err(FormatError::Short);
    }
    if rd32(d, 60) != image_crc(b, total) {
        return Err(FormatError::Crc);
    }
    let header = FlightHeader::decode(&b[..HEADER_LEN])?;
    let layout = RegionLayout { sources: header.sources, ring_slots: header.ring_slots };
    let rings_len = layout.len() - RegionLayout::FIRST_RING;
    if (header.sources != 0 && layout.ring(0).map(|r| r.len()) != Some(ring_len)) || RINGS_AT + rings_len + console_len != total {
        return Err(FormatError::Invalid("section lengths"));
    }
    let (arch, reason) = (CrashArch::from_code(d[12]), CrashReason::from_code(d[13]));
    let detail = CrashDetail::decode(arch, reason, rd32(d, 16), &b[DETAIL_AT..DETAIL_AT + DETAIL_LEN])?;
    let fatal = match rd16(d, 14) & FLAG_FATAL_RECORD {
        0 => None,
        _ => Some(FatalRecord::decode(&b[FATAL_AT..FATAL_AT + FATAL_RECORD_LEN])?),
    };
    Ok(CrashSlot {
        header, detail, fatal, console_dropped: rd64(d, 32),
        rings: &b[RINGS_AT..RINGS_AT + rings_len], ring_len,
        console: &b[RINGS_AT + rings_len..total], image: &b[..total],
    })
}

/// Reads slot `copy`, which must hold a sequence of its own parity.
pub fn decode_copy(b: &[u8], copy: SlotCopy) -> Result<CrashSlot<'_>, FormatError> {
    let slot = decode_slot(b)?;
    if SlotCopy::for_seq(slot.seq()) != copy {
        return Err(FormatError::Invalid("slot copy"));
    }
    Ok(slot)
}

/// The newest crash the device has already reported, kept in `/var/crash/last_harvested_id`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Harvested {
    pub seq: u64,
    pub boot_id: u64,
}

impl Harvested {
    /// `seq=<decimal> boot=<16 hex digits>\n`
    pub fn encode(&self, out: &mut [u8; 64]) -> usize {
        let mut w = SliceWriter { buf: out, len: 0 };
        let _ = writeln!(w, "seq={} boot={:016x}", self.seq, self.boot_id);
        w.len
    }

    pub fn parse(text: &[u8]) -> Option<Self> {
        let text = core::str::from_utf8(text).ok()?.trim();
        let mut words = text.split(' ');
        let seq = words.next()?.strip_prefix("seq=")?.parse().ok()?;
        let boot_id = u64::from_str_radix(words.next()?.strip_prefix("boot=")?, 16).ok()?;
        words.next().is_none().then_some(Self { seq, boot_id })
    }
}

/// A fatal record retained in RAM by the previous boot (`flight_format::read_region`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamFatal {
    pub header: FlightHeader,
    pub record: FatalRecord,
    pub later_fatals: u64,
}

/// What the next boot reports.
#[derive(Clone, Copy, Debug)]
pub enum Pick<'a> {
    /// A whole slot image.
    Slot(CrashSlot<'a>),
    /// Only the RAM record: the disk write never finished, or the device had no extent.
    Ram(RamFatal),
}

impl Pick<'_> {
    /// The crashed boot's id: the report's name.
    pub fn boot_id(&self) -> u64 {
        match self { Self::Slot(s) => s.header.boot_id, Self::Ram(r) => r.header.boot_id }
    }

    /// What `last_harvested_id` says once this report is saved: a RAM record keeps the
    /// sequence it was found beside.
    pub fn harvested(&self, last: Option<Harvested>) -> Harvested {
        match self {
            Self::Slot(s) => Harvested { seq: s.seq(), boot_id: s.header.boot_id },
            Self::Ram(r) => Harvested { seq: last.map_or(0, |l| l.seq), boot_id: r.header.boot_id },
        }
    }
}

/// The crash the device has not reported yet, if any: the valid slot with the highest sequence
/// above `last`, else a RAM record whose boot neither slot holds and that was not the last one
/// reported. Call again after saving one, with `last` advanced, to drain both.
pub fn pick_newest_unharvested<'a>(slot_a: &'a [u8], slot_b: &'a [u8], ram: Option<RamFatal>, last: Option<Harvested>) -> Option<Pick<'a>> {
    let slots = [decode_copy(slot_a, SlotCopy::A).ok(), decode_copy(slot_b, SlotCopy::B).ok()];
    let newest = slots.iter().flatten().filter(|s| last.is_none_or(|l| s.seq() > l.seq)).max_by_key(|s| s.seq());
    if let Some(slot) = newest {
        return Some(Pick::Slot(*slot));
    }
    let ram = ram?;
    let boot = ram.header.boot_id;
    let known = slots.iter().flatten().any(|s| s.header.boot_id == boot) || last.is_some_and(|l| l.boot_id == boot);
    (!known).then_some(Pick::Ram(ram))
}

/// The sequence the next crash of this boot writes: past every valid slot and the last report,
/// so it lands in the slot that does not hold the newest image.
pub fn next_seq(slot_a: &[u8], slot_b: &[u8], last: Option<Harvested>) -> u64 {
    let slots = [decode_copy(slot_a, SlotCopy::A).ok(), decode_copy(slot_b, SlotCopy::B).ok()];
    let top = slots.iter().flatten().map(|s| s.seq()).chain(last.map(|l| l.seq)).max().unwrap_or(0);
    top.wrapping_add(1).max(1)
}

/// A `fmt::Write` into a fixed buffer that drops what does not fit.
pub struct SliceWriter<'a> {
    pub buf: &'a mut [u8],
    pub len: usize,
}

impl Write for SliceWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

struct Hex(Option<u64>);

impl fmt::Display for Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 { Some(v) => write!(f, "{v:#018x}"), None => f.write_str("?") }
    }
}

fn write_record(r: &FatalRecord, w: &mut dyn Write) -> fmt::Result {
    writeln!(w, "flight record: cause={:?} cpu={} subsystem={} evidence={:?} action={:?} at={} ms epoch={}",
        r.cause, r.cpu, r.subsystem.0, r.evidence, r.action, r.timestamp_ns / 1_000_000, r.exec_generation)?;
    let c = &r.cpu_state;
    writeln!(w, "  thread={:?} ip={} sp={} fp={} privilege={:?} irqs_masked={:?} fault_va={}",
        c.thread, Hex(c.ip), Hex(c.sp), Hex(c.fp), c.privilege, c.irqs_masked, Hex(r.mm.fault_va))?;
    let l = &r.lock;
    if l.held_spin_mask.is_some() || l.held_mutex_mask.is_some() || l.awaited_rank.is_some() || l.owner.is_some() {
        writeln!(w, "  locks: spin_mask={} mutex_mask={} awaited_rank={:?} owner={:?}", Hex(l.held_spin_mask), Hex(l.held_mutex_mask), l.awaited_rank, l.owner)?;
    }
    Ok(())
}

/// The report's first line: what `/var/crash/index` readers and DevHub show as its summary.
pub fn write_summary(pick: &Pick<'_>, w: &mut dyn Write) -> fmt::Result {
    match pick {
        Pick::Slot(s) => {
            let d = &s.detail;
            write!(w, "MakepadOS crash: {:?} on {} core {} pc={} (boot {:016x}, seq {}, epoch {}, up {} ms)",
                d.reason, d.arch.name(), d.core, Hex(d.pc), s.header.boot_id, s.seq(), s.header.exec_generation, d.uptime_ns / 1_000_000)
        }
        Pick::Ram(r) => {
            let rec = &r.record;
            write!(w, "MakepadOS crash: {:?} (RAM record only) core {} pc={} (boot {:016x}, epoch {}, at {} ms)",
                CrashReason::from_cause(rec.cause), rec.cpu, Hex(rec.cpu_state.ip), r.header.boot_id, rec.exec_generation, rec.timestamp_ns / 1_000_000)
        }
    }
}

/// The human-readable report saved as `/var/crash/<boot id>.txt`: the summary line, registers,
/// frames, the flight record, the rings' newest events and the console tail.
pub fn write_report(pick: &Pick<'_>, w: &mut dyn Write) -> fmt::Result {
    write_summary(pick, w)?;
    w.write_str("\n")?;
    match pick {
        Pick::Ram(r) => {
            writeln!(w, "source: the previous boot's retained RAM flight record (no disk slot was written)")?;
            write_record(&r.record, w)?;
            writeln!(w, "later fatals: {}", r.later_fatals)
        }
        Pick::Slot(s) => {
            let d = &s.detail;
            writeln!(w, "source: crash slot {:?} (seq {}), {} bytes, reset cause {:?}", SlotCopy::for_seq(s.seq()), s.seq(), s.image.len(), s.header.reset_cause)?;
            writeln!(w, "pc={} sp={} lr={} fp={}", Hex(d.pc), Hex(d.sp), Hex(d.lr), Hex(d.fp))?;
            writeln!(w, "fault_addr={} syndrome={} flags={} vector={:?}", Hex(d.fault_addr), Hex(d.syndrome), Hex(d.flags), d.vector)?;
            for (i, r) in d.gprs().iter().enumerate() {
                write!(w, "{}{}={:#018x}", if i % 4 == 0 { "" } else { " " }, d.arch.gpr_name(i), r)?;
                if i % 4 == 3 || i + 1 == d.gprs().len() {
                    w.write_str("\n")?;
                }
            }
            writeln!(w, "backtrace ({} frames):", d.frames().len())?;
            for (i, f) in d.frames().iter().enumerate() {
                if d.scanned_from == Some(i as u8) {
                    writeln!(w, "  -- from here a stack scan: return-address candidates, some may be stale --")?;
                }
                writeln!(w, "  #{i:<2} {f:#018x}")?;
            }
            if let Some(r) = &s.fatal {
                write_record(r, w)?;
            }
            for (i, ring) in s.rings().enumerate() {
                match ring {
                    Ok(ring) => {
                        let stats = ring.stats();
                        writeln!(w, "ring {i}: {} events kept, {} torn, {} lost", stats.recovered, stats.torn, stats.lost)?;
                        let n = ring.events().count();
                        for e in ring.events().skip(n.saturating_sub(8)) {
                            let (source, kind, detail) = crate::flight_format::split_event_tag(e.event.tag);
                            writeln!(w, "  #{} t={} ns source={} kind={} detail={:#x} args={:#x} {:#x}", e.ticket, e.event.tsc_ns, source, kind, detail, e.event.arg0, e.event.arg1)?;
                        }
                    }
                    Err(e) => writeln!(w, "ring {i}: unreadable: {e:?}")?,
                }
            }
            writeln!(w, "console tail ({} bytes, {} older bytes dropped):", s.console.len(), s.console_dropped)?;
            let text = s.console;
            // The tail may start inside a UTF-8 sequence: show the valid text after it.
            let start = text.iter().position(|&b| b & 0xC0 != 0x80).unwrap_or(text.len());
            for chunk in text[start..].utf8_chunks() {
                w.write_str(chunk.valid())?;
                if !chunk.invalid().is_empty() {
                    w.write_str("\u{fffd}")?;
                }
            }
            if !text.ends_with(b"\n") {
                w.write_str("\n")?;
            }
            Ok(())
        }
    }
}

/// The report's name: `<16 hex digits of the boot id>`.
pub fn report_name(boot_id: u64, out: &mut [u8; 16]) -> &str {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, o) in out.iter_mut().enumerate() {
        *o = HEX[(boot_id >> (60 - 4 * i) & 0xF) as usize];
    }
    core::str::from_utf8(out).unwrap_or("")
}

/// The index after adding `name`: one name per line, oldest first, at most `MAX_KEPT_REPORTS`.
/// Returns the index's length and the names that fell off its front, for the caller to delete.
pub fn index_push<'a>(old: &'a [u8], name: &'a str, out: &mut [u8]) -> Option<(usize, impl Iterator<Item = &'a str> + 'a)> {
    let old = core::str::from_utf8(old).ok()?;
    let names = || old.lines().map(str::trim).filter(|l| !l.is_empty() && *l != name);
    let keep = MAX_KEPT_REPORTS - 1;
    let drop = names().count().saturating_sub(keep);
    let mut w = SliceWriter { buf: out, len: 0 };
    for n in names().skip(drop) {
        writeln!(w, "{n}").ok()?;
    }
    writeln!(w, "{name}").ok()?;
    if w.len == w.buf.len() {
        return None;
    }
    let len = w.len;
    Some((len, old.lines().map(str::trim).filter(move |l| !l.is_empty() && *l != name).take(drop)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flight_ring::{FlightEvent, FlightRing};
    use crate::policy::health::SubsystemId;
    use std::string::String;
    use std::vec;
    use std::vec::Vec;

    fn detail() -> CrashDetail {
        let mut d = CrashDetail::new(CrashArch::Aarch64, CrashReason::SyncFault, 3, 42_000_000);
        d.pc = Some(0xffff_0000_0040_1234);
        d.sp = Some(0xffff_0000_0100_0f00);
        d.lr = Some(0xffff_0000_0040_1000);
        d.fault_addr = Some(0xdead_0000);
        d.syndrome = Some(0x9600_0045);
        let regs: Vec<u64> = (0..31).map(|i| 0x1000 + i).collect();
        d.set_gprs(&regs);
        d.push_frame(0xffff_0000_0040_2000);
        d
    }

    fn record() -> FatalRecord {
        let mut r = FatalRecord::new(0xb007, 2, 41_000_000, 3, FatalCause::CpuException, SubsystemId(1));
        r.cpu_state.ip = Some(0x1111);
        r.mm.fault_va = Some(0x2222);
        r
    }

    fn image(seq: u64, boot_id: u64, console: &[u8]) -> Vec<u8> {
        let mut buf = vec![0xa5u8; CRASH_SLOT_LEN];
        let ring = FlightRing::<8>::new();
        for i in 0..11 {
            assert!(ring.push(FlightEvent { tsc_ns: i, tag: crate::flight_format::event_tag(1, 2, i as u32), arg0: i, arg1: !i }));
        }
        let mut b = SlotBuilder::new(&mut buf, seq, boot_id, 2, &detail(), Some(&record())).unwrap();
        assert!(b.push_ring(8, |out| ring.write_image(out)));
        assert!(b.push_ring(8, |out| ring.write_image(out)));
        assert!(!b.push_ring(4, |out| FlightRing::<4>::new().write_image(out)), "rings of one slot share a shape");
        b.push_console(b"older ", console);
        let len = b.finish();
        assert_eq!(len % 4096, 0);
        buf.truncate(len);
        buf
    }

    fn extent(a: Option<&[u8]>, b: Option<&[u8]>) -> Vec<u8> {
        let mut e = vec![0u8; CRASH_EXTENT_BYTES as usize];
        for (copy, img) in [(SlotCopy::A, a), (SlotCopy::B, b)] {
            if let Some(img) = img {
                let r = copy.byte_range();
                e[r.start..r.start + img.len()].copy_from_slice(img);
            }
        }
        e
    }

    #[test]
    fn slot_round_trips_every_section() {
        let img = image(5, 0xabcd, b"panic: oops\n");
        let s = decode_copy(&img, SlotCopy::B).unwrap();
        assert_eq!((s.seq(), s.header.boot_id, s.header.exec_generation, s.header.reset_cause), (5, 0xabcd, 2, ResetCause::Panic));
        let mut want = detail();
        want.fill_from_record(&record());
        assert_eq!(s.detail, want);
        assert_eq!(s.detail.gprs().len(), 31);
        assert_eq!(s.fatal, Some(record()));
        assert_eq!(s.console, b"older panic: oops\n");
        let rings: Vec<_> = s.rings().map(|r| r.unwrap()).collect();
        assert_eq!(rings.len(), 2);
        let events: Vec<u64> = rings[0].events().map(|e| e.event.tsc_ns).collect();
        assert_eq!(events, (3..11).collect::<Vec<_>>());
        assert_eq!(decode_copy(&img, SlotCopy::A).unwrap_err(), FormatError::Invalid("slot copy"));
    }

    #[test]
    fn torn_or_foreign_images_are_rejected() {
        let img = image(4, 1, b"x\n");
        let total = decode_slot(&img).unwrap().image.len();
        for at in [0, 70, 200, 900, 1300, total - 1] {
            let mut torn = img.clone();
            torn[at] ^= 0x40;
            assert!(decode_slot(&torn).is_err(), "a flipped byte at {at} passed");
        }
        // A write cut after its first block: the rest is the slot's previous contents.
        let mut cut = image(6, 1, &[b'y'; 9000]);
        let old = image(4, 1, &[b'z'; 9000]);
        let n = cut.len();
        cut[4096..].copy_from_slice(&old[4096..n]);
        assert_eq!(decode_slot(&cut).unwrap_err(), FormatError::Crc);
        assert_eq!(decode_slot(&[0u8; CRASH_SLOT_LEN]).unwrap_err(), FormatError::Magic);
        assert_eq!(decode_slot(&img[..100]).unwrap_err(), FormatError::Short);
        assert_eq!(decode_slot(&img[..img.len() - 4096]).unwrap_err(), FormatError::Short);
    }

    #[test]
    fn newest_valid_generation_wins_and_harvested_ones_are_skipped() {
        let (a, b) = (image(4, 0x44, b"four\n"), image(5, 0x55, b"five\n"));
        let e = extent(Some(&a), Some(&b));
        let (sa, sb) = (&e[SlotCopy::A.byte_range()], &e[SlotCopy::B.byte_range()]);
        let Some(Pick::Slot(s)) = pick_newest_unharvested(sa, sb, None, None) else { panic!() };
        assert_eq!(s.seq(), 5);
        let Some(Pick::Slot(s)) = pick_newest_unharvested(sa, sb, None, Some(Harvested { seq: 4, boot_id: 0x44 })) else { panic!() };
        assert_eq!(s.seq(), 5);
        assert!(pick_newest_unharvested(sa, sb, None, Some(Harvested { seq: 5, boot_id: 0x55 })).is_none());
        assert_eq!(next_seq(sa, sb, Some(Harvested { seq: 5, boot_id: 0x55 })), 6);
        // The next crash writes slot A (seq 6); torn, it leaves B's harvested 5 the newest.
        let mut torn = image(6, 0x66, b"six\n");
        torn[100] ^= 1;
        let e = extent(Some(&torn), Some(&b));
        let (sa, sb) = (&e[SlotCopy::A.byte_range()], &e[SlotCopy::B.byte_range()]);
        assert!(pick_newest_unharvested(sa, sb, None, Some(Harvested { seq: 5, boot_id: 0x55 })).is_none());
        assert_eq!(next_seq(sa, sb, Some(Harvested { seq: 5, boot_id: 0x55 })), 6);
        // A fresh extent: nothing to report, and the first crash is sequence 1 in slot B.
        let e = extent(None, None);
        assert!(pick_newest_unharvested(&e[..CRASH_SLOT_LEN], &e[CRASH_SLOT_LEN..], None, None).is_none());
        assert_eq!(next_seq(&e[..CRASH_SLOT_LEN], &e[CRASH_SLOT_LEN..], None), 1);
    }

    #[test]
    fn ram_record_fills_in_only_for_a_boot_no_slot_or_report_holds() {
        let b = image(5, 0x55, b"five\n");
        let e = extent(None, Some(&b));
        let (sa, sb) = (&e[SlotCopy::A.byte_range()], &e[SlotCopy::B.byte_range()]);
        let header = |boot_id| FlightHeader { generation: 9, boot_id, exec_generation: 0, reset_cause: ResetCause::Unknown, lost_optional_events: 0, sources: 0, ring_slots: 0 };
        let ram = |boot_id| Some(RamFatal { header: header(boot_id), record: record(), later_fatals: 0 });
        let last = Some(Harvested { seq: 5, boot_id: 0x55 });
        assert!(pick_newest_unharvested(sa, sb, ram(0x55), last).is_none(), "the slot already told this boot's story");
        let Some(p @ Pick::Ram(_)) = pick_newest_unharvested(sa, sb, ram(0x77), last) else { panic!() };
        assert_eq!(p.harvested(last), Harvested { seq: 5, boot_id: 0x77 });
        assert!(pick_newest_unharvested(sa, sb, ram(0x77), Some(p.harvested(last))).is_none());
        // Slot first, then the RAM record of a later boot whose write never landed.
        let Some(p) = pick_newest_unharvested(sa, sb, ram(0x77), None) else { panic!() };
        assert!(matches!(p, Pick::Slot(_)));
        assert!(matches!(pick_newest_unharvested(sa, sb, ram(0x77), Some(p.harvested(None))), Some(Pick::Ram(_))));
    }

    #[test]
    fn console_keeps_the_newest_bytes_that_fit() {
        let mut buf = vec![0u8; CRASH_SLOT_LEN];
        let mut b = SlotBuilder::new(&mut buf, 1, 1, 0, &detail(), None).unwrap();
        let room = b.console_room();
        let older = vec![b'o'; room];
        b.push_console(&older, b"NEWEST");
        assert_eq!(b.finish(), CRASH_SLOT_LEN);
        let s = decode_slot(&buf).unwrap();
        assert_eq!(s.console.len(), room);
        assert!(s.console.ends_with(b"oNEWEST"));
        assert_eq!(s.console_dropped, 6);
        assert_eq!(s.fatal, None);
    }

    #[test]
    fn encode_works_in_a_caller_buffer_without_the_heap() {
        // The fatal path's buffer is a static; a stack array stands in for it here.
        let mut buf = [0u8; CRASH_SLOT_LEN];
        let mut d = CrashDetail::new(CrashArch::X86_64, CrashReason::Watchdog, 0, 1);
        let read = |a: u64| match a { 0x1010 => Some(0x1020), 0x1018 => Some(0xbbbb), 0x1020 => Some(0x1008), 0x1028 => Some(0xcccc), _ => None };
        assert_eq!(d.walk_frame_pointers(0x1010, 0x2000..0x2100, read), 0, "a frame outside the stack is not read");
        // A chain that points back down stops instead of looping.
        assert_eq!(d.walk_frame_pointers(0x1010, 0x1000..0x1100, read), 2);
        assert_eq!(d.frames(), &[0xbbbb, 0xcccc]);
        // Without frame pointers: words that point into the text, once per run, within bounds.
        let words = [0x5000, 0xa010, 0xa010, 0x9fff, 0xa020, 0xb000, 0xa030];
        let scan = |a: u64| words.get(((a - 0x3000) / 8) as usize).copied();
        assert_eq!(d.scan_stack(0x3000..0x3000 + 6 * 8, 0xa000..0xb000, 64, scan), 2, "the last word lies past the stack");
        assert_eq!((d.frames(), d.scanned_from), (&[0xbbbb, 0xcccc, 0xa010, 0xa020][..], Some(2)));
        let mut b = SlotBuilder::new(&mut buf, 2, 7, 0, &d, None).unwrap();
        b.push_console(b"", b"wd\n");
        let len = b.finish();
        let s = decode_copy(&buf[..len], SlotCopy::A).unwrap();
        assert_eq!((s.detail.reason, s.header.reset_cause), (CrashReason::Watchdog, ResetCause::SupervisorWatchdog));
        let mut text = String::new();
        write_report(&Pick::Slot(s), &mut text).unwrap();
        assert!(text.starts_with("MakepadOS crash: Watchdog on x86_64 core 0 pc=? (boot 0000000000000007, seq 2"), "{text}");
        assert!(text.contains("#1  0x000000000000cccc\n  -- from here a stack scan"), "{text}");
        assert!(text.contains("#3  0x000000000000a020"), "{text}");
        assert_eq!(s.detail.scanned_from, Some(2));
        assert!(text.ends_with("wd\n"), "{text}");
    }

    #[test]
    fn report_text_names_registers_and_the_record() {
        let img = image(3, 0x1234_5678_9abc_def0, "\u{e9}t\u{e9}\n".as_bytes());
        let s = decode_slot(&img).unwrap();
        let mut text = String::new();
        write_report(&Pick::Slot(s), &mut text).unwrap();
        for needle in ["SyncFault on aarch64 core 3 pc=0xffff000000401234", "x30=0x000000000000101e", "fault_addr=0x00000000dead0000",
            "syndrome=0x0000000096000045", "flight record: cause=CpuException", "ring 1: 8 events kept", "older \u{e9}t\u{e9}\n"] {
            assert!(text.contains(needle), "{needle:?} not in:\n{text}");
        }
        let mut name = [0; 16];
        assert_eq!(report_name(0x1234_5678_9abc_def0, &mut name), "123456789abcdef0");
    }

    #[test]
    fn harvested_marker_and_fifo_index() {
        let h = Harvested { seq: 12, boot_id: 0xfeed };
        let mut b = [0; 64];
        let n = h.encode(&mut b);
        assert_eq!(&b[..n], b"seq=12 boot=000000000000feed\n");
        assert_eq!(Harvested::parse(&b[..n]), Some(h));
        assert_eq!(Harvested::parse(b"seq=x boot=1"), None);
        let mut index = String::new();
        let mut out = [0u8; 1024];
        let mut dropped = Vec::new();
        for i in 0..20 {
            let name = std::format!("{i:016x}");
            let (len, gone) = index_push(index.as_bytes(), &name, &mut out).unwrap();
            dropped.extend(gone.map(String::from));
            index = String::from_utf8(out[..len].to_vec()).unwrap();
        }
        assert_eq!(index.lines().count(), MAX_KEPT_REPORTS);
        assert!(index.starts_with("0000000000000004\n") && index.ends_with("0000000000000013\n"));
        assert_eq!(dropped, (0..4).map(|i| std::format!("{i:016x}")).collect::<Vec<_>>());
        // Saving the same name again moves it to the back instead of keeping two.
        let (len, mut gone) = index_push(index.as_bytes(), "0000000000000004", &mut out).unwrap();
        assert!(gone.next().is_none());
        let again = std::str::from_utf8(&out[..len]).unwrap();
        assert_eq!((again.lines().count(), again.lines().last()), (MAX_KEPT_REPORTS, Some("0000000000000004")));
    }
}
